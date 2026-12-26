# E2E test for VMs declared in the host config (ADR-0022, chunk 9): the NixOS
# module renders a VM, and the *unchanged* rootless CLI sees and boots it as
# an unprivileged user. This is the ADR's test paragraph minus its
# autoStart clause, plus the host-declared provider's CLI visibility (the
# gateway-side provider resolution is inference-gateway's to check), the
# declared egress policy end to end, and the declared gateway (ADR-0020): a
# second declared VM switches it on from the host config, the guest reaches
# it, and the runtime gateway/model verbs are refused — while a data-dir
# poison that switches the gateway on is ignored like the egress half:
#
#   1. the machine declares a VM via the module, run here as `alice`;
#   2. `soda ls` shows it before any start (declared) — for
#      every user on the host, not just alice: a declaration is host-wide;
#   3. `soda create` refuses the name, pointing at the definition;
#   4. `soda start --net` as alice materializes the data dir (meta.toml,
#      port, disks) and boots; `soda ssh` works;
#   5. a host-config change (mem) applies after a restart, while state —
#      the port assignment, the creation time, the disks' contents —
#      survives;
#   6. `soda rm` deletes only the data dir and says the definition remains;
#      the next `start` re-materializes the VM.
#
# The policy subtests pin ADR-0022's rules with real egress probes
# against a listener on the machine itself: the guest may reach the
# allowed port and not the blocklisted one; for a VM that does not allow
# runtime overlays (the default) the runtime editing verbs (`soda policy
# allow`, `policy edit`) are refused with a pointer at
# `minnixsoda.vms.agent.policy` and a poison `policy.toml` written into
# the data dir is not consulted (a restart keeps enforcing the
# definition); and a host-config policy change reaches a running VM only
# via `soda policy push` — the switch never touches it — and at the next
# start on its own. The `ov` subtests pin the overlay tier: a VM declared
# with `policy.allowRuntimeOverlays = true` merges runtime rules over its
# base live, the base owns the gateway settings (a hand-written
# `[gateway]` in the overlay is refused at the merge), and the stance is
# sealed at start — flipping the option mid-run changes nothing until the
# stop/start that picks it up.
#
# Like persist-modes/start-ssh-ready, the test VM has no network, so the
# guest cannot be nix-built at `start` time: it is prebuilt here and handed
# to minnixsoda through its MINNIXSODA_NIX_BUILD seam. The prebuilt guest is a
# *stand-in* built from the shared fixture (./guest), not from the
# definition's rendered input — what the CLI *resolves* is still proven
# here: the stub records its argv, so the test asserts the build was pointed
# at the definition's guest dir (`resolve_guest_dir`, ADR-0022), not at any
# user-owned layer. The other half — that the module's *rendered*
# configuration.nix really parses and evaluates through mkGuest — is
# mkguest-pin's job (it evaluates the module's own render); the bytes are
# pinned by module-render.
#
# The `nixos-rebuild switch` of step 5 is driven through a specialisation:
# the machine config declares a second generation with the VM's mem raised,
# built alongside this one, and the test activates it the way nixos-rebuild
# does after building — `switch-to-configuration test`, the documented
# specialisation command (and what upstream's switch-test.nix drives). The
# eval/build halves of a switch are exercised by module-render, mkguest-pin
# and this check's own build; the part under test here is the /etc swap and
# what the CLI does with the new generation: nothing until the next start.
#
# Needs nested virtualization on the build host (a KVM guest inside the
# test VM). Run: nix build .#checks.x86_64-linux.declarative-vms
{
  nixpkgs,
  minnixsoda,
}:
{
  pkgs,
  lib,
  ...
}:
let
  vmName = "agent";

  # The VM the host declares, run as alice below: small sizes (the disks
  # are sparse either way), persist full so state survives across the
  # restart below.
  vmConfig = {
    cpus = 1;
    mem = "1024M";
    disk = "1G";
    homeDisk = "256M";
    persist = "full";
  };

  # The egress target of the policy subtests: an address the test script
  # assigns to the machine at runtime, outside the addresses QEMU's SLIRP
  # net hands out (the nested guest's own passt netns mirrors the same
  # 10.0.2.0/24, but in its own namespace — 10.0.2.99 is free in the host
  # netns and unreachable-by-accident in the guest's).
  policyTarget = "10.0.2.99";

  # A data-dir policy the declared VM must not read: allows everything —
  # and switches the gateway on with an alias of its own, so the probes
  # below prove the gateway half is dead the same way the egress half is.
  poisonPolicy = pkgs.writeText "policy.toml" ''
    version = 1

    [[rules]]
    kind = "ip"
    cidr = "0.0.0.0/0"

    [gateway]
    enabled = true

    [[models]]
    alias = "poison"
    provider = "example"
    model = "poison-model"
  '';

  # The stand-in guest, prebuilt like persist-modes' (the test VM has no
  # network; see the header). Layered with curl: the gateway subtests call
  # the gateway from inside the guest, the way a client would.
  guest = import ../guest/mkGuest.nix {
    guestDir = ./guest-curl;
    system = pkgs.stdenv.hostPlatform.system;
    nixpkgs = nixpkgs.outPath;
  };

  # The MINNIXSODA_NIX_BUILD seam (see persist-modes): print the prebuilt guest
  # in `nix-build -A kernel -A initrd -A store -A toplevel` order — and
  # record the argv, so the test can assert which guest dir the CLI
  # resolved for the build.
  fakeNixBuild = pkgs.writeShellScript "fake-nix-build" ''
    printf '%s\n' "$@" >> /tmp/sb-nix-build-args.log
    printf '%s\n' ${guest.kernel} ${guest.initrd} ${guest.store} ${guest.toplevel}
  '';

  # minnixsoda as the unprivileged user (it is rootless by design), with a short
  # runtime dir (unix socket paths must stay under SUN_LEN).
  sb = pkgs.writeShellScriptBin "sb" ''
    exec ${pkgs.util-linux}/bin/runuser -u alice -- env \
      HOME=/home/alice XDG_RUNTIME_DIR=/run/sb \
      MINNIXSODA_NIX_BUILD=${fakeNixBuild} \
      ${lib.getExe minnixsoda} "$@"
  '';

  # The same CLI as a second unprivileged user (bob): a declared VM is
  # host-wide (ADR-0022), so his `soda ls` sees it the same as alice's —
  # the visibility the removed per-VM `user` option used to gate.
  sbb = pkgs.writeShellScriptBin "sbb" ''
    exec ${pkgs.util-linux}/bin/runuser -u bob -- env \
      HOME=/home/bob XDG_RUNTIME_DIR=/run/sbb \
      ${lib.getExe minnixsoda} "$@"
  '';
in
{
  name = "minnixsoda-declarative-vms";

  nodes.machine = {
    virtualisation = {
      memorySize = 4096;
      cores = 2;
      diskSize = 4096;
    };
    boot.kernelModules = [
      "kvm-amd"
      "kvm-intel"
    ];

    imports = [ (import ../nixos-module.nix) ];

    minnixsoda.vms.${vmName} = vmConfig // {
      # The declared egress policy (ADR-0006/0022): the guest may reach the
      # probe target on 8099, and 8098 is on the blocklist — refused
      # without parking, so the probes below are fast and deterministic.
      # The runtime editing verbs are refused for a declared VM; the
      # enforcement e2e is the probes in the test script.
      policy = {
        rules = [
          {
            kind = "ip";
            cidr = policyTarget;
            ports = "8099";
            proto = "tcp";
          }
        ];
        blocklist = [
          {
            kind = "ip";
            cidr = policyTarget;
            ports = "8098";
          }
        ];
      };
    };

    # A second declared VM with its gateway on (ADR-0020/0022): the
    # `[gateway]` half of the base policy plus a declared alias, proven
    # end to end below — the `service` rule the guest needs is rendered
    # by `enable` itself (policy.rules declares none), the guest reaches
    # the gateway, and the alias resolves the host-declared provider
    # (its credential refusal quotes the env var only that file names —
    # the proof of which file was read), the runtime gateway/model
    # verbs are refused, and the one surviving runtime verb, `quota
    # grant`, writes the ledger. Same stand-in guest and sizes as
    # agent's.
    minnixsoda.vms.gwd = vmConfig // {
      gateway = {
        enable = true;
        models = [
          {
            alias = "ex";
            provider = "example";
            model = "example-model";
          }
        ];
      };
    };

    # A third declared VM that allows runtime policy overlays (ADR-0022's
    # base ∪ overlay): its base allows the probe target on 8099 only; the
    # overlay subtests below add 8098 at runtime and prove the merge, the
    # base-owned settings, and the stop/start-only stance change.
    minnixsoda.vms.ov = vmConfig // {
      policy = {
        allowRuntimeOverlays = true;
        rules = [
          {
            kind = "ip";
            cidr = policyTarget;
            ports = "8099";
            proto = "tcp";
          }
        ];
      };
    };

    # A host-declared provider (ADR-0022): the bytes are module-render's;
    # this test pins that the *CLI* sees the host declaration — `provider
    # ls` marks it `host`, `provider show` resolves it — and that a
    # declared VM does not resolve providers from the user's own dir (the
    # gateway e2e for that is inference-gateway's).
    minnixsoda.providers.example = {
      description = "an example provider, never dialed in this test";
      api = "openai";
      baseUrl = "https://example.invalid/v1";
      auth.env = "EXAMPLE_KEY";
    };

    # The host-config change of step 5: a second generation with the VM's
    # mem raised, built (and GC-rooted) with this one. `nixos-rebuild
    # switch` to it is the activation below — which must not touch the
    # running VM; the new definition is picked up at the next start.
    # (mkForce: the specialisation overrides the base config's value.)
    # Its policy also grows an allow rule for the blocklisted 8098 — an
    # allow rule wins over a blocklist entry, and the push subtest below
    # proves a running VM sees the change only via `soda policy push`.
    specialisation.resized.configuration.minnixsoda.vms.${vmName} = {
      mem = lib.mkForce "2048M";
      policy.rules = [
        {
          kind = "ip";
          cidr = policyTarget;
          ports = "8098";
          proto = "tcp";
        }
      ];
    };

    # The stance flip of the overlay subtests (ADR-0022): a second
    # generation with ov's overlays turned back off, built (and
    # GC-rooted) with this one. Activating it must not change what the
    # *running* ov accepts — the stance is sealed at start — only what a
    # stop/start picks up.
    specialisation.overlays-off.configuration.minnixsoda.vms.ov.policy.allowRuntimeOverlays =
      lib.mkForce false;

    # The egress targets: the test script assigns ${policyTarget} to the
    # machine, and these listeners greet every connection — the policy
    # probes read the greeting, because a bare TCP connect cannot tell
    # allowed from parked-for-approval (the proxy accepts first either
    # way), nor allowed from dialed-but-nobody-home. One listener per
    # probe port: 8099 is allowed by the base policy, 8098 is blocklisted
    # until the resized specialisation's allow rule wins over the entry.
    systemd.services.policy-target = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.nmap}/bin/ncat -lk --sh-exec 'echo POLICY_OK' 8099";
    };
    systemd.services.policy-target-blocked = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.nmap}/bin/ncat -lk --sh-exec 'echo POLICY_OK' 8098";
    };

    users.users.alice = {
      isNormalUser = true;
      extraGroups = [ "kvm" ];
    };
    users.users.bob = {
      isNormalUser = true;
    };
    systemd.tmpfiles.rules = [
      "d /run/sb 0700 alice users -"
      "d /run/sbb 0700 bob users -"
    ];

    environment.systemPackages = [
      sb
      sbb
      pkgs.openssh
    ];
  };

  testScript = ''
    import json
    import shlex

    VM = "agent"
    D = "/home/alice/.local/share/minnixsoda"
    VMDIR = f"{D}/{VM}"
    DEF = f"/etc/minnixsoda/vms/{VM}"
    ARGS_LOG = "/tmp/sb-nix-build-args.log"

    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -c /dev/kvm")

    def start():
        # Detached start; its own output goes to a file so the backgrounded
        # supervisor never holds the test driver's pipe open. `start --net`
        # itself blocks until the guest is reachable over SSH.
        machine.succeed(f"sb start {VM} --net >/tmp/start.log 2>&1")
        machine.wait_until_succeeds(f"sb ssh {VM} -- true", timeout=900)

    def stop():
        machine.succeed(f"sb stop {VM}")
        # The supervisor releases the data-disk lock last — after deleting
        # the scratch disks — so a free lock means the stop has completed.
        machine.wait_until_succeeds(f"flock -n {VMDIR}/data.img.lock true", timeout=300)

    def guest(cmd):
        return machine.succeed(f"sb ssh {VM} -- '{cmd}'")

    def guest_vm(vm, cmd):
        return machine.succeed(f"sb ssh {vm} -- {shlex.quote(cmd)}")

    # The declared gateway, called from inside the guest the way a client
    # would (ADR-0020): the reserved name resolves only through the
    # proxy's DNS. Returns (status, response text).
    GW_URL = "http://inference.minnixsoda.internal"

    def gw_request(vm, path, body):
        out = guest_vm(
            vm,
            "curl -sS -m 20 -o /tmp/resp -w '%{http_code}'"
            " -H 'content-type: application/json'"
            f" -d {shlex.quote(json.dumps(body))} {GW_URL}{path}; echo; cat /tmp/resp",
        )
        status, _, text = out.partition("\n")
        return int(status), text

    # The egress-probe target: an address the script assigns to the machine
    # itself; the proxy dials allowed flows from the host netns, so a
    # connect proves the policy allowed it.
    T = "10.0.2.99"

    def egress(port, allowed):
        # A bare TCP connect cannot tell allowed from denied: the proxy
        # accepts every connection first and parks unmatched ones for
        # approval. So the probe reads the listener's greeting — data
        # flows only when the proxy actually dialed the target — and a
        # parked flow just runs into the timeout.
        cmd = f'timeout 6 bash -c "exec 3<>/dev/tcp/{T}/{port}; head -c 8 <&3"'
        try:
            out = guest(cmd)
        except Exception:
            out = ""  # parked (or reset): no data within the timeout
        assert ("POLICY_O" in out) == allowed, (port, out)

    def egress_vm(vm, port, allowed):
        # `egress`, from inside another guest.
        cmd = f'timeout 6 bash -c "exec 3<>/dev/tcp/{T}/{port}; head -c 8 <&3"'
        try:
            out = guest_vm(vm, cmd)
        except Exception:
            out = ""
        assert ("POLICY_O" in out) == allowed, (vm, port, out)

    def start_vm(vm):
        machine.succeed(f"sb start {vm} --net >/tmp/start-{vm}.log 2>&1")
        machine.wait_until_succeeds(f"sb ssh {vm} -- true", timeout=900)

    def stop_vm(vm):
        machine.succeed(f"sb stop {vm}")
        machine.wait_until_succeeds(
            f"flock -n /home/alice/.local/share/minnixsoda/{vm}/data.img.lock true",
            timeout=300,
        )

    def meta_field(field):
        out = machine.succeed(f"sed -n 's/^{field} = //p' {VMDIR}/meta.toml")
        return out.strip().strip('"')

    def ls_row():
        listing = machine.succeed("sb ls")
        rows = [l.split() for l in listing.splitlines()[1:]]
        row = next(r for r in rows if r[0] == VM)
        return listing, row

    with subtest("the module rendered the definition under /etc/minnixsoda"):
        definition = machine.succeed(f"cat {DEF}/definition.toml")
        assert 'name = "agent"' in definition, definition
        assert 'cpus = 1' in definition and 'mem = "1024M"' in definition, definition
        assert 'disk = "1G"' in definition and 'homeDisk = "256M"' in definition, definition
        assert 'persist = "full"' in definition, definition
        conf = machine.succeed(f"cat {DEF}/guest/configuration.nix")
        assert 'networking.hostName = "agent";' in conf, conf
        # The pin is the host's own nixpkgs source, resolved through the
        # /etc → /etc/static → store symlink chain.
        pin = machine.succeed(f"readlink -f {DEF}/guest/nixpkgs").strip()
        assert pin == "${nixpkgs.outPath}", pin

    with subtest("a declared provider is visible to the CLI as host"):
        provider = machine.succeed("cat /etc/minnixsoda/providers/example.toml")
        assert 'api = "openai"' in provider, provider
        assert 'base_url = "https://example.invalid/v1"' in provider, provider
        assert 'env = "EXAMPLE_KEY"' in provider, provider
        # `provider ls` marks provenance host/user (ADR-0022); alice has no
        # user providers, so the host one is the whole listing.
        listing = machine.succeed("sb provider ls")
        row = next(l.split() for l in listing.splitlines() if l.startswith("example"))
        assert row[1] == "host", listing
        assert row[2] == "openai" and "https://example.invalid/v1" in row[3], listing
        # Host-level resolution finds it (show prints the file on stdout;
        # the provenance line goes to stderr).
        shown = machine.succeed("sb provider show example")
        assert 'base_url = "https://example.invalid/v1"' in shown, shown

    with subtest("the declared policy renders read-only and shows with provenance"):
        pol = machine.succeed(f"cat {DEF}/policy.toml")
        assert pol.startswith("# minnixsoda egress policy"), pol
        assert 'cidr = "10.0.2.99"' in pol and 'ports = "8099"' in pol, pol
        assert 'ports = "8098"' in pol, pol
        shown = machine.succeed("sb policy show --vm agent")
        assert "declared in the host config" in shown, shown
        assert 'cidr = "10.0.2.99"' in shown, shown
        assert "# live: not running" in shown, shown

    with subtest("runtime policy edits are refused, pointing at the host config"):
        out = machine.fail("sb policy allow ip 10.9.9.9 --vm agent 2>&1")
        assert "is declared in the host config" in out, out
        assert "minnixsoda.vms.agent.policy" in out, out
        # Refused before any write: no data-dir policy appears.
        machine.succeed(f"test ! -e {VMDIR}/policy.toml")
        out = machine.fail("sb policy edit --vm agent 2>&1")
        assert "runtime policy edits" in out, out

    with subtest("a declared VM lists as declared before it is ever started"):
        listing, row = ls_row()
        # The row carries the definition's shape (host config is
        # authoritative), and there is no state to probe yet.
        assert row[1:5] == ["1", "1024M", "1G", "full"], listing
        assert row[5] == "declared", listing
        assert " ".join(row[6:]) == "never started", listing

    with subtest("a declared VM lists for every user, not just alice"):
        # A declaration is host-wide: bob — a different unprivileged
        # user, with no state of his own — sees the same row alice does.
        listing = machine.succeed("sbb ls")
        rows = [l.split() for l in listing.splitlines()[1:]]
        row = next(r for r in rows if r[0] == VM)
        assert row[1:5] == ["1", "1024M", "1G", "full"], listing
        assert row[5] == "declared", listing
        assert " ".join(row[6:]) == "never started", listing

    with subtest("create refuses a declared name, pointing at the definition"):
        out = machine.fail(f"sb create {VM} 2>&1")
        assert "is declared in the host config" in out, out
        assert f"{DEF}/definition.toml" in out, out
        machine.succeed(f"test ! -e {VMDIR}")

    with subtest("rm before a first start says there is no state to remove"):
        out = machine.fail(f"sb rm {VM} --yes 2>&1")
        assert "has not been started" in out, out
        assert "no VM state to remove" in out, out
        assert "remains" in out, out

    with subtest("the first start materializes the data dir and boots"):
        machine.succeed(f"rm -f {ARGS_LOG}")
        start()
        # meta.toml, exactly what `create` would have written from the
        # definition: the shape fields and an allocator-assigned ssh port,
        # and no dotfile record (collections are not part of a definition).
        meta = machine.succeed(f"cat {VMDIR}/meta.toml")
        assert 'name = "agent"' in meta, meta
        assert 'cpus = 1' in meta and 'mem = "1024M"' in meta, meta
        assert 'disk = "1G"' in meta and 'home_disk = "256M"' in meta, meta
        assert 'persist = "full"' in meta, meta
        assert "dotfiles" not in meta, meta
        machine.succeed(f"test -e {VMDIR}/data.img && test -e {VMDIR}/home.img")
        # The data dir gets no policy: a declared VM's policy is the
        # definition's read-only render (ADR-0022), never materialized
        # into user state.
        machine.succeed(f"test ! -e {VMDIR}/policy.toml")
        # The guest input came from the definition: the build ran against
        # the rendered guest dir, not any user-owned layer.
        args = machine.succeed(f"tr '\\n' ' ' < {ARGS_LOG}")
        assert f"--argstr guestDir {DEF}/guest " in args, args
        assert "up" in guest("echo up")
        port = meta_field("ssh_port")
        created = meta_field("created")
        mem_before = int(guest("grep MemTotal /proc/meminfo").split()[1])

    with subtest("the guest's egress follows the declared policy"):
        # The probe target: an address on the machine itself. The allow
        # rule's port connects through the proxy; the blocklisted port is
        # refused at once (no approval parking) and logged.
        machine.succeed(f"ip addr add {T}/32 dev eth0")
        machine.wait_for_unit("policy-target.service")
        machine.wait_for_unit("policy-target-blocked.service")
        egress(8099, True)
        egress(8098, False)
        logs = machine.succeed(f"sb logs {VM}")
        assert "BLOCK" in logs, logs

    with subtest("a started declared VM lists as declared and running"):
        listing, row = ls_row()
        assert row[5] == "declared", listing
        assert " ".join(row[6:]) == "running", listing

        # State on both disks (persist = full keeps them): the markers must
        # survive the restart below.
        guest("echo data > /var/work/keep && echo home > /root/keep")

    with subtest("a user-written data-dir policy.toml is not consulted"):
        # A poison policy allowing everything — if the start path read it,
        # the blocklisted port would connect after the restart below.
        machine.succeed(
            f"runuser -u alice -- install -D -m 0644 ${poisonPolicy} {VMDIR}/policy.toml"
        )
        # `policy show` says the stale file is dead instead of letting it
        # read as the policy in force.
        shown = machine.succeed("sb policy show --vm agent")
        assert "exists but is not consulted" in shown, shown
        stop()
        start()
        egress(8098, False)
        egress(8099, True)
        # The poison's gateway half is dead the same way: the base leaves
        # agent's gateway off, so the reserved address answers nothing —
        # and the poison's model alias never shows in a listing.
        out = machine.fail(
            "sb ssh agent -- 'curl -sS -m 20 http://inference.minnixsoda.internal/' 2>&1"
        )
        assert "minnixsoda inference gateway" not in out, out
        listing = machine.succeed("sb model ls --vm agent")
        assert "'agent' has no model aliases" in listing, listing
        assert "soda model add" not in listing, listing

    with subtest("a declared VM's gateway comes from the host config"):
        # gwd's base switches the gateway on; the `service` rule the guest
        # needs is rendered with it — policy.rules declares none — so the
        # guest reaches it and gets its greeting. Its alias is declared
        # with it: the listing shows the row resolved through the
        # host-declared provider, and a request for the alias is refused
        # quoting the credential env var only that host-declared file
        # names — the proof of which file was read. A name without an
        # alias is refused without touching any provider. The runtime
        # verbs stay refused — the base owns the settings — while
        # `quota grant`, the one verb that writes state rather than
        # policy, still works (ADR-0022).
        pol = machine.succeed("cat /etc/minnixsoda/vms/gwd/policy.toml")
        assert "[gateway]" in pol and "enabled = true" in pol, pol
        # The rule `enable` rendered — exactly once, not also next to a
        # declared one (gwd's policy.rules is empty).
        assert 'kind = "service"' in pol and 'name = "inference"' in pol, pol
        assert pol.count('name = "inference"') == 1, pol
        assert '[[models]]' in pol and 'alias = "ex"' in pol, pol
        machine.succeed("sb start gwd --net >/tmp/start-gwd.log 2>&1")
        machine.wait_until_succeeds("sb ssh gwd -- true", timeout=900)
        out = guest_vm("gwd", f"curl -sS -m 20 {GW_URL}/")
        assert "minnixsoda inference gateway" in out, out
        listing = machine.succeed("sb model ls --vm gwd")
        assert "-> example/example-model" in listing, listing
        assert "(openai, limited)" in listing, listing
        # A fresh alias is metered and starts at zero: the request is
        # refused with the grant hint — the one runtime verb that still
        # works for a declared VM, since the ledger is state, not policy
        # (ADR-0022). Granting unblocks the request, which then dies at
        # the credential: the refusal quotes the env var only the
        # host-declared provider file names — the proof of which file
        # was read (the provider's own API route, since the gateway does
        # not translate between API shapes).
        status, text = gw_request(
            "gwd", "/v1/chat/completions", {"model": "ex", "messages": []}
        )
        assert status == 429, (status, text)
        assert "token quota for 'ex' on VM 'gwd' is used up" in text, text
        assert "soda quota grant ex <tokens> --vm gwd" in text, text
        out = machine.succeed("sb quota grant ex 5k --vm gwd")
        assert "granted 5000 tokens to 'ex' on 'gwd'" in out, out
        status, text = gw_request(
            "gwd", "/v1/chat/completions", {"model": "ex", "messages": []}
        )
        assert status == 500, (status, text)
        assert "provider 'example': environment variable EXAMPLE_KEY is not set" in text, text
        status, text = gw_request("gwd", "/api/chat", {"model": "nope", "messages": []})
        assert status == 404, (status, text)
        assert "no such alias" in text, text
        shown = machine.succeed("sb quota show --vm gwd")
        assert "gateway: enabled, guest access: granted" in shown, shown
        assert "ex" in shown and "5000" in shown, shown
        out = machine.fail("sb gateway disable --vm gwd 2>&1")
        assert "is declared in the host config" in out, out
        assert "minnixsoda.vms.gwd.gateway" in out, out
        out = machine.fail("sb model add nope example/nope --vm gwd 2>&1")
        assert "is declared in the host config" in out, out
        out = machine.fail("sb quota unlimited ex --vm gwd 2>&1")
        assert "is declared in the host config" in out, out
        machine.succeed("sb stop gwd")
        machine.wait_until_succeeds(
            "flock -n /home/alice/.local/share/minnixsoda/gwd/data.img.lock true",
            timeout=300,
        )

    with subtest("a declared VM with overlays merges runtime rules over the base"):
        # ov allows runtime overlays (ADR-0022's base ∪ overlay): the base
        # allows the probe target on 8099 only, and the runtime verb below
        # adds 8098 — the same port agent blocklists, here merely unruled —
        # landing in the data-dir overlay and going live without a restart.
        OVDIR = f"{D}/ov"
        machine.succeed("test -f /etc/minnixsoda/vms/ov/definition.toml")
        definition = machine.succeed("cat /etc/minnixsoda/vms/ov/definition.toml")
        assert "allowRuntimeOverlays = true" in definition, definition
        start_vm("ov")
        machine.succeed(f"test ! -e {OVDIR}/policy.toml")
        egress_vm("ov", 8099, True)
        egress_vm("ov", 8098, False)
        out = machine.succeed("sb policy allow ip 10.0.2.99 --ports 8098 --vm ov")
        assert "allow ip 10.0.2.99 ports 8098" in out, out
        # The overlay is data-dir state, seeded with the overlay header —
        # and it went live without a restart.
        overlay = machine.succeed(f"cat {OVDIR}/policy.toml")
        assert overlay.startswith("# minnixsoda runtime policy overlay"), overlay
        egress_vm("ov", 8098, True)
        egress_vm("ov", 8099, True)
        # `policy show` makes the split obvious: the read-only base, then
        # the runtime overlay on top of it, with the composed version live.
        shown = machine.succeed("sb policy show --vm ov")
        assert "read-only base" in shown, shown
        assert "runtime overlay" in shown, shown
        assert "# live: running, policy v" in shown, shown

        # The base owns the settings (ADR-0022): the gateway/model/quota-mode
        # verbs stay refused even with overlays on — an overlay may only
        # add rules — while the one state-writing verb still works.
        out = machine.fail("sb gateway enable --vm ov 2>&1")
        assert "minnixsoda.vms.ov.gateway" in out, out
        out = machine.fail("sb model add nope example/nope --vm ov 2>&1")
        assert "minnixsoda.vms.ov.gateway" in out, out
        out = machine.fail("sb quota unlimited nope --vm ov 2>&1")
        assert "minnixsoda.vms.ov.gateway" in out, out
        # A hand-written [gateway] in the overlay is refused at the merge,
        # never silently ignored: push fails loudly naming it, and the
        # running VM keeps its policy.
        machine.succeed(
            f"runuser -u alice -- sh -c 'printf \"\\n[gateway]\\nenabled = true\\n\" >> {OVDIR}/policy.toml'"
        )
        out = machine.fail("sb policy push --vm ov 2>&1")
        assert "gateway" in out, out
        machine.succeed(
            f"runuser -u alice -- sed -i '/^\\[gateway\\]$/,$d' {OVDIR}/policy.toml"
        )
        machine.succeed("sb policy push --vm ov")

        # The stance is sealed at start (ADR-0022): flipping
        # allowRuntimeOverlays in the host config — activating the
        # overlays-off generation here — changes nothing for the running
        # VM: the edit still lands (the supervisor's snapshot governs),
        # and only a stop/start picks the flip up.
        machine.succeed(
            "test -x /run/current-system/specialisation/overlays-off/bin/switch-to-configuration"
        )
        # Activating a generation repoints /run/current-system at it, so
        # keep the base system's path for the switch back below.
        base_system = machine.succeed("readlink -f /run/current-system").strip()
        machine.succeed(
            "/run/current-system/specialisation/overlays-off/bin/switch-to-configuration test 2>&1"
        )
        definition = machine.succeed("cat /etc/minnixsoda/vms/ov/definition.toml")
        assert "allowRuntimeOverlays = false" in definition, definition
        out = machine.succeed("sb policy allow ip 10.0.2.99 --ports 8098 --vm ov")
        assert "no change" in out, out
        egress_vm("ov", 8098, True)
        stop_vm("ov")
        # After the stop/start the definition governs: edits are refused
        # with a pointer at the option, push composes the base alone, and
        # the overlay sits in the data dir unread.
        start_vm("ov")
        out = machine.fail("sb policy allow ip 10.0.2.99 --ports 8097 --vm ov 2>&1")
        assert "allowRuntimeOverlays = true" in out, out
        assert "stop/start" in out, out
        out = machine.succeed("sb policy push --vm ov")
        assert "comes from the host config" in out, out
        assert "exists but is not consulted" in out, out
        egress_vm("ov", 8098, False)
        egress_vm("ov", 8099, True)

        # Reactivating the base generation and restarting picks the
        # overlays back up: the data-dir overlay survived and applies
        # again.
        machine.succeed(f"{base_system}/bin/switch-to-configuration test 2>&1")
        definition = machine.succeed("cat /etc/minnixsoda/vms/ov/definition.toml")
        assert "allowRuntimeOverlays = true" in definition, definition
        stop_vm("ov")
        start_vm("ov")
        out = machine.succeed("sb policy allow ip 10.0.2.99 --ports 8098 --vm ov")
        assert "no change" in out, out
        egress_vm("ov", 8098, True)
        stop_vm("ov")

    with subtest("a host-config change applies at the next start, state survives"):
        # `nixos-rebuild switch` to the resized generation: activating it is
        # what swaps the /etc/minnixsoda symlinks to the new store paths.
        machine.succeed("test -x /run/current-system/specialisation/resized/bin/switch-to-configuration")
        machine.succeed("/run/current-system/specialisation/resized/bin/switch-to-configuration test 2>&1")
        definition = machine.succeed(f"cat {DEF}/definition.toml")
        assert 'mem = "2048M"' in definition, definition
        # The switch never touches the running VM (ADR-0022)…
        assert "still up" in guest("echo still up")
        # …while the listing already shows the definition's new shape — the
        # host config is authoritative for the row.
        listing, row = ls_row()
        assert row[2] == "2048M", listing
        assert " ".join(row[6:]) == "running", listing

        # The switch also changed the policy: the definition now allows the
        # blocklisted 8098 (an allow rule wins over a blocklist entry) — but
        # the running VM is untouched, so 8098 is still refused…
        egress(8098, False)
        # …and `policy show` sees the drift: the live version is the old
        # base's, the definition's differs.
        shown = machine.succeed("sb policy show --vm agent")
        assert "definition is v" in shown, shown
        # A push swaps the new base in live, without a restart.
        out = machine.succeed("sb policy push --vm agent")
        assert "comes from the host config" in out, out
        egress(8098, True)
        assert "still up" in guest("echo still up")

        stop()
        start()
        # The record is refreshed from the definition (no lying meta), while
        # what only the data dir can know — the port assignment (ADR-0011)
        # and the creation time — survives.
        assert meta_field("mem") == "2048M"
        assert meta_field("ssh_port") == port
        assert meta_field("created") == created
        # The guest really boots with the new memory…
        mem_after = int(guest("grep MemTotal /proc/meminfo").split()[1])
        assert mem_after > mem_before * 1.5, (mem_before, mem_after)
        # …and the disks' contents survived the reshape.
        assert guest("cat /var/work/keep").strip() == "data"
        assert guest("cat /root/keep").strip() == "home"
        # The new base applies at the next start too: 8098 stays allowed.
        egress(8098, True)
        stop()

    with subtest("rm deletes only the data dir; the definition remains"):
        out = machine.succeed(f"sb rm {VM} --yes 2>&1")
        assert f"removed VM '{VM}' and its disks" in out, out
        assert f"the definition at {DEF}/definition.toml remains" in out, out
        assert f"re-created on the next `soda start {VM}`" in out, out
        machine.succeed(f"test ! -e {VMDIR}")
        machine.succeed(f"test -f {DEF}/definition.toml")
        # Back to never-started in the listing — the declaration survives.
        listing, row = ls_row()
        assert row[5] == "declared", listing
        assert " ".join(row[6:]) == "never started", listing

    with subtest("the next start re-materializes the VM from the definition"):
        start()
        machine.succeed(f"test -f {VMDIR}/meta.toml")
        assert "up" in guest("echo up")
        stop()
  '';
}
