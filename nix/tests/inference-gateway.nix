# Integration test for the inference gateway (ADR-0020) against a real Ollama
# server: services.ollama runs on the test VM with qwen3:0.6b loaded from the
# nix store (./ollama-model.nix), and a real sodabox VM calls it through its
# gateway the way a client in the guest would.
#
# It checks the whole path (guest → passt → TPROXY → gateway → Ollama), both
# API formats against a real server (Ollama's native API, and its
# OpenAI-compatible /v1), that the tokens Ollama reports are booked to the
# quota ledger, that a used-up quota is refused, that unlimited use is
# unmetered, and that revoking access hides the gateway again.
#
# It also pins the provider resolution rules (ADR-0022): the host declares
# providers through the NixOS module, the user's own dir holds same-named
# poison files pointing at a dead port, and a second, *declared* VM (`gwd`)
# runs beside the user VM (`gw`). Which dir a VM's gateway actually reads is
# therefore observable: the user VM must keep working off its own files
# (every subtest below runs with the host's same-named `ollama` poison in
# place), the declared VM must serve off the host's file, and a provider that
# exists only in the user's dir must be missing for it.
#
# Like persist-modes, the sodabox guest is prebuilt here (the test VM has no
# network) and handed to sodabox through its SODABOX_NIX_BUILD seam. Needs
# nested virtualization on the build host.
# Run: nix build .#checks.x86_64-linux.inference-gateway
{ nixpkgs, sodabox }:
{ pkgs, lib, ... }:
let
  model = pkgs.callPackage ./ollama-model.nix { } {
    model = "qwen3";
    tag = "0.6b";
    hash = "sha256-X7UFNEWOoH5tdfeFK9AYQ90yOvRkHbCwpTVrkH7RqDw=";
  };

  guest = import ../guest/mkGuest.nix {
    guestDir = ./guest-gateway;
    system = pkgs.stdenv.hostPlatform.system;
    nixpkgs = nixpkgs.outPath;
  };

  fakeNixBuild = pkgs.writeShellScript "fake-nix-build" ''
    printf '%s\n' ${guest.kernel} ${guest.initrd} ${guest.store} ${guest.toplevel}
  '';

  # sodabox as the unprivileged user, with a short runtime dir (unix socket
  # paths must stay under SUN_LEN).
  sb = pkgs.writeShellScriptBin "sb" ''
    exec ${pkgs.util-linux}/bin/runuser -u alice -- env \
      HOME=/home/alice XDG_RUNTIME_DIR=/run/sb \
      SODABOX_NIX_BUILD=${fakeNixBuild} \
      ${lib.getExe sodabox} "$@"
  '';

  # Two providers for the same server: Ollama's native API, and its
  # OpenAI-compatible /v1 (with a credential command, which Ollama ignores,
  # so the credential path runs too).
  ollamaProvider = pkgs.writeText "ollama.toml" ''
    description = "Ollama on the test VM, native API"
    api = "ollama"
    base_url = "http://127.0.0.1:11434"
  '';
  ollamaOpenaiProvider = pkgs.writeText "ollama-openai.toml" ''
    description = "Ollama on the test VM, OpenAI-compatible API"
    api = "openai"
    base_url = "http://127.0.0.1:11434/v1"
    auth = { command = ["echo", "host-side-key"] }
  '';
  # A user-dir poison file for the declared VM: same name as the host's
  # `ollama-host`, but a dead port — if `gwd`'s gateway read the user's
  # dir, its alias would dial this and fail.
  ollamaHostPoison = pkgs.writeText "ollama-host.toml" ''
    description = "poison: a user file a declared VM must not read"
    api = "ollama"
    base_url = "http://127.0.0.1:1"
  '';
in
{
  name = "sodabox-inference-gateway";

  nodes.machine = {
    virtualisation = {
      memorySize = 8192;
      cores = 4;
      diskSize = 4096;
    };
    boot.kernelModules = [
      "kvm-amd"
      "kvm-intel"
    ];

    imports = [ (import ../nixos-module.nix) ];

    # Host-declared providers (ADR-0022), rendered under /etc/sodabox.
    # `ollama` is a poison for the user VM — if `gw` resolved the host's
    # file instead of its own, its aliases would dial a dead port — and
    # `ollama-host` is the declared VM's real provider, shadowed in the
    # user's dir by a same-named poison file.
    sodabox.providers = {
      ollama = {
        description = "poison: the host's same-named shadow of the user's ollama";
        api = "ollama";
        baseUrl = "http://127.0.0.1:1";
      };
      ollama-host = {
        description = "Ollama on the test VM, native API (host-declared)";
        api = "ollama";
        baseUrl = "http://127.0.0.1:11434";
      };
    };

    # The declared VM (ADR-0022): resolves its providers from the host
    # config only — never from alice's own dir, which holds the poison
    # files above.
    sodabox.vms.gwd = {
      user = "alice";
      cpus = 1;
      mem = "1024M";
      disk = "1G";
      homeDisk = "256M";
      persist = "full";
    };

    services.ollama.enable = true;
    # Lay the model out in Ollama's (writable) models dir as symlinks into the
    # store: no 500 MB copy, and Ollama sees an ordinary pulled model.
    # Except the manifest: cp -rs leaves it a symlink to a file called "0.6b",
    # which newer Ollama refuses (a pull stores the manifest as a
    # blobs/sha256-<digest> blob and symlinks the tag to it, and a manifest
    # symlink that points at anything else is bad). A plain file — the legacy
    # manifest layout — is still parsed, and it's ~1 KiB, so copy that for
    # real.
    systemd.services.ollama.preStart = ''
      mkdir -p "$OLLAMA_MODELS"
      cp -rsf --no-preserve=mode ${model}/. "$OLLAMA_MODELS"/
      cp --remove-destination \
        ${model}/manifests/registry.ollama.ai/library/qwen3/0.6b \
        "$OLLAMA_MODELS"/manifests/registry.ollama.ai/library/qwen3/0.6b
    '';

    users.users.alice = {
      isNormalUser = true;
      extraGroups = [ "kvm" ];
    };
    systemd.tmpfiles.rules = [ "d /run/sb 0700 alice users -" ];

    environment.systemPackages = [
      sb
      pkgs.openssh
      pkgs.curl
    ];
  };

  testScript = ''
    import json
    import shlex

    VM = "gw"
    D = f"/home/alice/.local/share/sodabox/{VM}"
    URL = "http://inference.sodabox.internal"

    def sb(args, vm=VM):
        return machine.succeed(f"sb {args} --vm {vm}")

    def guest(cmd, vm=VM):
        return machine.succeed(f"sb ssh {vm} -- {shlex.quote(cmd)}")

    def request(path, body, stream=False, vm=VM):
        """POST `body` from inside the guest; returns (status, response text)."""
        payload = shlex.quote(json.dumps(body))
        out = guest(
            f"curl -sS -m 600 -o /tmp/resp -w '%{{http_code}}'"
            " -H 'content-type: application/json'"
            " -H 'authorization: Bearer guest-placeholder'"
            f" -d {payload} {URL}{path}; echo; cat /tmp/resp",
            vm=vm,
        )
        status, _, text = out.partition("\n")
        return int(status), text

    def ledger():
        text = machine.succeed(f"cat {D}/quota.jsonl")
        return [json.loads(l) for l in text.splitlines() if l.strip()]

    def usage_entries(alias):
        return [e for e in ledger() if e["alias"] == alias and e["reason"] in ("usage", "unmetered")]

    def wait_for_usage(alias, n):
        """Usage is booked when the response body ends, just after curl returns."""
        machine.wait_until_succeeds(
            f"test $(grep -c '\"alias\":\"{alias}\".*\"reason\":\"\\(usage\\|unmetered\\)\"' {D}/quota.jsonl) -ge {n}",
            timeout=60,
        )

    def balance(alias):
        return sum(e["delta"] for e in ledger() if e["alias"] == alias)

    def chat(alias, content="Say hi."):
        return {"model": alias, "messages": [{"role": "user", "content": content}]}

    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -c /dev/kvm")

    with subtest("ollama serves qwen3:0.6b from the nix store"):
        machine.wait_for_unit("ollama.service")
        machine.wait_for_open_port(11434)
        tags = json.loads(machine.succeed("curl -sf http://127.0.0.1:11434/api/tags"))
        assert [m["name"] for m in tags["models"]] == ["qwen3:0.6b"], tags

    with subtest("set up a VM with the gateway"):
        for name, src in [
            ("ollama", "${ollamaProvider}"),
            ("ollama-openai", "${ollamaOpenaiProvider}"),
            ("ollama-host", "${ollamaHostPoison}"),
        ]:
            machine.succeed(
                f"runuser -u alice -- install -D -m 0644 {src}"
                f" /home/alice/.config/sodabox/providers/{name}.toml"
            )
        machine.succeed(f"sb create {VM} --disk 1G --home-disk 256M --cpus 1")
        sb("gateway enable")
        sb("allow service inference")
        sb("model add qwen ollama/qwen3:0.6b --initial-quota 100k")
        sb("model add qwen-oa ollama-openai/qwen3:0.6b --initial-quota 100k")
        sb("model add tiny ollama/qwen3:0.6b --initial-quota 1")
        machine.succeed(f"sb start {VM} --net >/tmp/start.log 2>&1")
        machine.wait_until_succeeds(f"sb ssh {VM} -- true", timeout=900)

    with subtest("the guest resolves the gateway and sees only its aliases"):
        assert "10.0.2.4" in guest("getent hosts inference.sodabox.internal")
        tags = json.loads(guest(f"curl -sf {URL}/api/tags"))
        assert sorted(m["name"] for m in tags["models"]) == ["qwen", "tiny"], tags
        models = json.loads(guest(f"curl -sf {URL}/v1/models"))
        assert [m["id"] for m in models["data"]] == ["qwen-oa"], models

    with subtest("ollama native chat, not streamed"):
        body = chat("qwen") | {"stream": False, "think": False, "options": {"num_predict": 8}}
        status, text = request("/api/chat", body)
        assert status == 200, text
        r = json.loads(text)
        assert r["done"] and r["eval_count"] > 0 and r["prompt_eval_count"] > 0, r
        wait_for_usage("qwen", 1)
        booked = usage_entries("qwen")[-1]
        assert booked["tokens"] == r["prompt_eval_count"] + r["eval_count"], (booked, r)

    with subtest("ollama native chat, streamed (Ollama's default)"):
        status, text = request("/api/chat", chat("qwen") | {"think": False, "options": {"num_predict": 8}})
        assert status == 200, text
        lines = [json.loads(l) for l in text.splitlines() if l.strip()]
        assert len(lines) > 1 and lines[-1]["done"], lines
        wait_for_usage("qwen", 2)
        assert usage_entries("qwen")[-1]["tokens"] == lines[-1]["prompt_eval_count"] + lines[-1]["eval_count"]

    with subtest("openai-compatible streaming gets usage the client didn't ask for"):
        status, text = request("/v1/chat/completions", chat("qwen-oa") | {"stream": True, "max_tokens": 8})
        assert status == 200, text
        assert "data: [DONE]" in text, text
        chunks = [json.loads(l[len("data:"):]) for l in text.splitlines()
                  if l.startswith("data:") and "[DONE]" not in l]
        usage = [c["usage"] for c in chunks if c.get("usage")]
        assert usage, "the gateway's include_usage didn't make Ollama report usage"
        wait_for_usage("qwen-oa", 1)
        u = usage[-1]
        cached = (u.get("prompt_tokens_details") or {}).get("cached_tokens", 0)
        assert usage_entries("qwen-oa")[-1]["tokens"] == u["prompt_tokens"] - cached + u["completion_tokens"]

    with subtest("balances match what was booked"):
        for alias in ["qwen", "qwen-oa"]:
            used = sum(e["tokens"] for e in usage_entries(alias))
            assert balance(alias) == 100_000 - used, (alias, balance(alias), used)
        shown = sb("quota show")
        assert "qwen-oa" in shown, shown

    with subtest("a used-up quota is refused before reaching Ollama"):
        # Balance 1: the first request is let through and takes it below zero.
        status, text = request("/api/generate", {"model": "tiny", "prompt": "Hi", "stream": False, "think": False, "options": {"num_predict": 4}})
        assert status == 200, text
        wait_for_usage("tiny", 1)
        assert balance("tiny") < 0
        status, text = request("/api/generate", {"model": "tiny", "prompt": "Hi", "stream": False})
        assert status == 403, (status, text)
        assert "soda quota grant tiny" in json.loads(text)["error"], text
        assert len(usage_entries("tiny")) == 1

    with subtest("unlimited use is served and booked as unmetered"):
        before = balance("tiny")
        sb("quota unlimited tiny")
        status, text = request("/api/generate", {"model": "tiny", "prompt": "Hi", "stream": False, "think": False, "options": {"num_predict": 4}})
        assert status == 200, text
        wait_for_usage("tiny", 2)
        last = usage_entries("tiny")[-1]
        assert last["reason"] == "unmetered" and last["delta"] == 0 and last["tokens"] > 0, last
        assert balance("tiny") == before

    with subtest("an unknown model is a 404 in the route's format"):
        status, text = request("/v1/chat/completions", chat("gpt-9"))
        assert status == 404 and json.loads(text)["error"]["code"] == "model_not_found", text

    with subtest("revoking access hides the gateway"):
        sb("revoke inference")
        # The guest may cache the answer for its TTL (30 s).
        machine.wait_until_succeeds(
            f"sb ssh {VM} -- '! getent hosts inference.sodabox.internal'", timeout=120
        )
        machine.fail(f"sb ssh {VM} -- 'curl -sf -m 10 http://10.0.2.4/api/tags'")
        logs = machine.succeed(f"sb logs {VM}")
        assert "BLOCK     tcp 10.0.2.4:80" in logs, logs

    machine.succeed(f"sb stop {VM}")

    with subtest("a declared VM resolves providers from the host config only"):
        # `gwd` is declared through the module (ADR-0022); its providers come
        # from /etc/sodabox/providers/ and, for now, from nowhere else: the
        # user's same-named `ollama-host` poison (a dead port) must not be
        # read, and the user-only `ollama-openai` must be missing for it.
        # Every subtest above already proved the other side — the user VM
        # kept working off its own `ollama` despite the host's same-named
        # poison.
        machine.succeed("sb start gwd --net >/tmp/start.log 2>&1")
        machine.wait_until_succeeds("sb ssh gwd -- true", timeout=900)

        # The host's file resolves without a warning; the user-only name
        # warns with the host-config hint, not a path under /etc (which is
        # read-only — “add a file there” would be a lie).
        out = machine.succeed(
            "sb model add qwen ollama-host/qwen3:0.6b --vm gwd --initial-quota 100k")
        assert "warning" not in out, out
        out = machine.succeed("sb model add qwen-oa ollama-openai/qwen3:0.6b --vm gwd 2>&1")
        assert "no provider 'ollama-openai' declared in the host config" in out, out
        sb("gateway enable", vm="gwd")
        sb("allow service inference", vm="gwd")

        # The alias serves off the host's provider file: the user's
        # same-named poison points at a dead port, so a served request is
        # the proof of which file was read.
        body = chat("qwen") | {"stream": False, "think": False, "options": {"num_predict": 8}}
        status, text = request("/api/chat", body, vm="gwd")
        assert status == 200, text
        r = json.loads(text)
        assert r["done"] and r["eval_count"] > 0, r

        # A provider that exists only in the user's dir is missing for the
        # declared VM — no fallback (ADR-0022, for now).
        status, text = request("/api/chat", chat("qwen-oa"), vm="gwd")
        assert status == 500, (status, text)
        assert "no provider 'ollama-openai'" in text, text

    with subtest("provider ls marks provenance, the host winning collisions"):
        listing = machine.succeed("sb provider ls")
        rows = {l.split()[0]: l.split() for l in listing.splitlines()}
        # The host's `ollama` poison wins the collision with the user's
        # real file — host-level commands see both, host first.
        assert rows["ollama"][1] == "host", listing
        assert "127.0.0.1:1" in rows["ollama"][3], listing
        # The declared VM's provider is the host's real one.
        assert rows["ollama-host"][1] == "host", listing
        assert "11434" in rows["ollama-host"][3], listing
        # The user-only provider is listed too, marked user.
        assert rows["ollama-openai"][1] == "user", listing
        assert "11434" in rows["ollama-openai"][3], listing

    machine.succeed("sb stop gwd")
  '';
}
