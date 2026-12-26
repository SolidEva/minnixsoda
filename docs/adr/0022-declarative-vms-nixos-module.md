# ADR-0022: Declarative VMs on NixOS — a host module

- **Status:** Proposed
- **Implemented (2026-12-18):** first cut — definitions, no policy
  overlay: the host module (`minnixsoda.vms.<name>`, resources + guest inputs
  only), the read-only definitions root under `/etc/minnixsoda`, and the
  unchanged rootless CLI seeing and booting declared VMs (`ls` labels,
  `create` refusal, first-`start` materialization, `rm` data-dir-only),
  with the render and nested-KVM e2e checks. The gateway/model-alias
  policy options, `autoStart` and the rest of this ADR are later commits.
- **Implemented (2026-12-19):** the base egress policy —
  `minnixsoda.vms.<name>.policy` renders `policy.toml` (rules + blocklist,
  validated at rebuild with the allowlist's own parsers; an unset policy
  is a declared deny-by-default, rendered for every declared VM). A
  declared VM's policy is the definition's alone for now — no overlay:
  the runtime editing verbs are refused with a pointer at the host
  config, a data-dir `policy.toml` is not consulted, `policy show`
  prints the read-only base with its provenance, and `policy push`
  live-swaps a switched base into a running VM. The nested-KVM e2e
  proves enforcement end to end: allowed and blocklisted probes, the
  ignored data-dir poison, and the push-after-switch flow.
- **Implemented (2026-12-18):** host-declared providers —
  `minnixsoda.providers.<name>` renders `/etc/minnixsoda/providers/<name>.toml`;
  a declared VM resolves its providers from there and, for now, from
  nowhere else; user VMs keep their own dir; `soda provider ls` marks
  provenance `host`/`user`.
- **Implemented (2026-12-19):** the declared gateway —
  `minnixsoda.vms.<name>.gateway` (`enable`, `quota`) renders `[gateway]`
  into the base policy: the guest reaches an enabled gateway through its
  `service` rule for `inference`, and the runtime gateway/model verbs
  stay refused (base-only, see below). The rebuild fails on the one
  dead shape instead of rendering it: a `quota` without `enable`.
  *Amended:* an `enable` without the service rule used to fail the
  rebuild too — nothing could ever reach that gateway, and a declared
  VM has no interactive start-time note to say so (`soda gateway
  enable` prints one for user VMs). `enable` now renders the `service`
  rule for `inference` into the base policy itself — the declarative
  counterpart of that note — with a rule declared in `policy.rules`
  winning and no duplicate rendered, so an enabled gateway is never
  configured but unreachable.
  `gateway.models` — the alias table, cross-checked against
  `minnixsoda.providers` — and `autoStart` are still later commits.
- **Implemented (2026-12-19):** the declared alias table —
  `minnixsoda.vms.<name>.gateway.models` renders `[[models]]` into the base
  policy: what the guest sends as `model`, which declared provider and
  upstream model it stands for, and the quota knobs `soda model add`
  writes (`initialQuota`, per-alias `quota = "unlimited"`). The rebuild
  fails on what the gateway would refuse at load (a bad alias, an alias
  twice) and on what only the module can see: a model whose `provider`
  is not declared in `minnixsoda.providers` — a declared VM has no
  user-dir fallback, so the alias could never resolve — and models for
  a gateway that is off. A per-alias `quota = "limited"` is refused as
  the no-op it is (the VM-wide mode can only be turned off per alias).
  `quota grant` keeps working (the ledger is state, not policy).
  `autoStart` is the remaining later commit.
- **Amended (2026-12-21):** the per-VM `user` option is removed — a declared
  VM is host-wide. `soda ls` lists every declared VM for every user (state
  still materializes in the running user's data dir), `definition.toml`
  carries no `user` key, and a same-named data dir is the declaration's
  state whoever started it. Definitions rendered by older generations keep
  loading — the stale `user` key is ignored. The deferred `autoStart` unit
  loses the VM-level user it was to read; it needs its own option (below).
- **Implemented (2026-12-23):** the runtime overlay —
  `minnixsoda.vms.<name>.policy.allowRuntimeOverlays` (default `false`)
  renders `allowRuntimeOverlays` into `definition.toml`; for a VM that
  sets it, the data-dir `policy.toml` becomes an additive overlay and the
  effective policy is base ∪ overlay — the deferred target below, landed
  opt-in. The stance is **sealed at start**: the supervisor snapshots it
  into the launch plan and answers it over the control socket, so the
  runtime verbs gate and compose on the snapshot and a flipped option
  reaches a running VM only via a stop/start. The base owns `[gateway]`
  and `[limits]`; the gateway/model/quota-mode verbs stay refused for
  declared VMs (providers resolve host-side only). The nested-KVM e2e
  proves the tier end to end: a live overlay grant, the refused
  hand-written `[gateway]`, and the stop/start-only stance change.
- **Date:** 2026-12-12
- **Deciders:** Project team
- **Supersedes / Superseded by:** — (amends [ADR-0010](0010-packaging-and-rootless.md) and
  [ADR-0012](0012-guest-definition-user-owned.md))

## Context

NixOS is minnixsoda's natural host — the guests are NixOS (ADR-0002), the flake
installs the CLI on NixOS (ADR-0010), and [microvm.nix](https://github.com/astro/microvm.nix)
is a named influence — but every VM is created **imperatively** today.
`soda create` flags set cpus/mem/disk/persist; everything else is hand-edited
files under the user's XDG dirs: guest packages and the nixpkgs pin in the
config dir (ADR-0012), egress rules, blocklist, gateway aliases and provider
files (ADR-0006/0020).

That drifts. Nothing in the host records why a VM has the shape it has;
rebuilding a machine, or reproducing a setup on another host, means re-typing
commands and hand-copying files. Users who manage their host declaratively
expect the host configuration to be the source of truth for the VMs that run
on it.

Forces in tension:

1. **Rootless, host-non-invasive, host-agnostic** (ADR-0001/0010); **no daemon**
   (ADR-0007). A NixOS module is a host integration: it must stay opt-in, add
   no privileged machinery, and fork no enforcement path.
2. **User-owned inputs** (ADR-0012): the guest's `configuration.nix` and its
   npins pin are deliberately hand-editable, so the user can audit and update
   what runs inside the VM. A declarative path *generates* those inputs
   instead — for the VMs it covers.
3. **Runtime workflows are imperative and live**: allow/revoke/block, profile
   merges, TUI approvals (ADR-0021), quota grants (ADR-0006/0015/0020).
   Declarativeness must not break them.
4. **Mutable state** — disks, the quota ledger, the event log, the SSH port
   assignment — cannot live in the Nix store.

## Decision

Ship an optional **NixOS module** (`nixosModules.minnixsoda`, also `.default`;
importable from the tarball at `nix/nixos-module.nix` for non-flake users) that
renders each declared `minnixsoda.vms.<name>` into a **read-only definition** in
the host store, exposed under `/etc/minnixsoda/`, and let the **unchanged rootless
machinery** consume it. The definition holds the immutable inputs — resources,
base policy, guest configuration with its pinned nixpkgs; all mutable state
stays in the running user's XDG dirs. Runtime policy edits on a declared VM
land in an additive **overlay** in the data dir; the effective policy is
**base ∪ overlay**. An optional `autoStart` generates a per-VM systemd unit
that **drops to the configured unprivileged user** (amending ADR-0010's "never
a system-level unit" for this opt-in case). No daemon, no root, no second
enforcement path.

## Details

### Option surface

```nix
# host flake
inputs.minnixsoda.url = "github:mguentner/minnixsoda";

# host configuration
{
  imports = [ minnixsoda.nixosModules.minnixsoda ];

  minnixsoda = {
    # host-wide inference providers (ADR-0020). `auth` is a command/env
    # reference — there is deliberately no option for a literal key.
    providers.mistral = {
      api = "mistral";
      baseUrl = "https://api.mistral.ai/v1";
      auth.command = [ "pass" "show" "llm/mistral" ];
    };

    vms.agent = {
      cpus = 12;
      mem = "4G";                  # the CLI's size vocabulary, rendered as-is
      disk = "8G";                 # data disk, sparse (ADR-0008)
      homeDisk = "1G";             # optional; default as `create`
      persist = "home";            # full | home | none (ADR-0014)
      autoStart = true;            # optional per-VM unit (see below)

      # guest inputs (ADR-0012), generated instead of materialized
      nixpkgs = inputs.nixpkgs;    # default: the host's own pkgs.path
      packages = [ pkgs.git pkgs.helix ];
      extraConfig = { programs.git.enable = true; };   # raw guest NixOS config

      # base policy (ADR-0006/0021) — the same [[rules]] vocabulary
      policy = {
        allowRuntimeOverlays = true;    # runtime edits land in an additive data-dir overlay (see below)
        rules = [
          { kind = "domain"; name = "api.anthropic.com"; scope = "exact"; ports = "443"; proto = "tcp"; }
          { kind = "service"; name = "inference"; }     # gateway access rule (gateway.enable renders it too)
        ];
        blocklist = [
          { kind = "domain"; name = "telemetry.example.com"; scope = "subdomains"; }
        ];
      };

      # inference gateway (ADR-0020)
      gateway = {
        enable = true;
        # quota = "unlimited";     # optional VM-wide mode
        models = [
          { alias = "big"; provider = "mistral"; model = "mistral-large-latest"; initialQuota = 1000000; }
        ];
      };
    };
  };
}
```

- The namespace is `minnixsoda`, not `services.minnixsoda` — there is no service
  (ADR-0007).
- VM names and sizes are validated with the same rules as `soda create`, so a
  definition renders byte-for-byte what the imperative path would write.
- `packages`/`extraConfig` generate the guest's `configuration.nix`. The
  module exposes no options for minnixsoda's base module — the non-negotiable
  *how* (kernel, store share, SSH bring-up) stays minnixsoda-owned (ADR-0012).
- `nixpkgs` takes a source (flake input, path). The default is the host's
  `pkgs.path`, so one pin moves host and guests together; pin it per VM to
  run a guest on stable while the host tracks unstable.

### Rendering: definitions in the store, state in XDG

```
/etc/minnixsoda/                          (environment.etc symlinks → store; atomic on switch)
  vms/<name>/
    definition.toml                    # name, cpus, mem, disk, homeDisk, persist
    policy.toml                        # base policy: [[rules]], [[blocklist]], [gateway], [[models]]
    guest/
      configuration.nix                # generated from packages + extraConfig
      nixpkgs                          # the pinned source (store path, GC-rooted by the host config)
  providers/<name>.toml                # host-wide provider definitions (ADR-0020)

$XDG_DATA_HOME/minnixsoda/<vm>/           (unchanged: user-owned, mutable)
  data.img / home.img                  # disks (ADR-0008/0014)
  meta.toml                            # runtime record: ssh_port, created, definition pointer
  policy.toml                          # the runtime overlay, for a VM that allows one (seeded at first edit)
  quota.jsonl, events.log, …           # state; the module never touches these
```

- **Definition = immutable inputs; data dir = mutable state.** Nothing of a
  declared VM is written into the user's config dir. The guest input resolves
  from the definition only (`resolve_guest_dir` gains the definitions root as
  a case; the user's `shared/` and `guests/<vm>/` are not consulted), so the
  host config is authoritative for what runs inside. Want to hand-edit a
  guest? Don't declare that VM.
- The definitions root is `/etc/minnixsoda` by default, overridable with
  `MINNIXSODA_SYSTEM_DIR` like the other `MINNIXSODA_*` knobs, which is also how
  the NixOS test points the CLI at a fixture.
- `soda ls` merges the definitions root with the data root and labels VMs
  `declared`/`user`. A declared VM lists for every user — it is host
  config, not anyone's private state — and its state materializes in the
  data dir of whoever starts it.
- `create` refuses a name that is host-declared, pointing at the definition.
  First `start` does what `create` would have: allocate the SSH port with the
  existing allocator (ADR-0011's stable-assignment rule is why the port stays
  in state, not in the definition), write the data-dir `meta.toml` record,
  and let `prepare_disks` make blank sparse disks (ADR-0008/0014).
- **Adoption:** a declared VM whose data dir already exists (a user VM of the
  same name) adopts it — disks, ledger and events survive, and resources,
  guest and base policy come from the definition from then on. *Amended
  2026-12-19:* the old `policy.toml` is left in place but **not consulted**
  (the first start and `policy show` say so); making it the overlay is
  deferred with the base ∪ overlay merge below. *Amended 2026-12-23:* with
  `allowRuntimeOverlays = true` the old file is the overlay after all —
  its rules apply again over the base, and a `[gateway]`/`[limits]` the
  base does not declare is the loud compose error below, never a silent
  override.
- `rm` on a declared VM deletes the data dir only and says the definition
  remains; the VM re-materializes on next `start`. Removing it for good means
  removing it from the host config.
- **The guest build is unchanged and lazy.** `start` runs the same impure
  `nix-build` of the shipped `mkGuest.nix` (ADR-0012) with the definition's
  guest dir as the argument; the pinned nixpkgs is already a store path, so
  there is no npins and no fetching, and content-addressed caching keeps
  later starts instant. `nixos-rebuild` renders definitions; it does **not**
  build guest closures, so switching stays cheap.

### Policy: base ∪ overlay

*Amended 2026-12-23.* The merge below has landed, **opt-in per VM**:
`minnixsoda.vms.<name>.policy.allowRuntimeOverlays` (default `false`)
renders `allowRuntimeOverlays` into the definition, and only a VM that
sets it true composes an overlay. For every other declared VM the
2026-12-19 state stands — the base is the whole policy:

- The base renders for every declared VM — an unset `policy` is a declared
  deny-by-default — validated at rebuild with the same parsers the proxy
  compiles rules with, so a rule the allowlist would refuse fails the
  `nixos-rebuild`, not the first connection. Its `version` is derived from
  the rendered content, so `policy show` can see a running VM lag its
  definition after a switch.
- **The runtime editing verbs are refused** — `allow`, `revoke`, `block`,
  `policy profile add`, `policy edit`, the TUI's approvals (ADR-0021), `gateway
  enable/disable`, `model add/rm`, `quota unlimited/limited` — with a
  pointer at `minnixsoda.vms.<name>.policy`: their writes would be dead.
  `quota grant` still works (the ledger is state, not policy, ADR-0020),
  and so do the read-only verbs.
- `soda policy show` prints the base with its provenance — and says when a
  data-dir `policy.toml` sits there unread (an adopted user VM's old
  file). `soda policy push` re-reads the base and live-swaps it into the
  running supervisor — that is also how a host-config change reaches a
  running VM without a restart.
- Otherwise, **`nixos-rebuild switch` never touches a running VM**: the new
  generation is picked up at the next `start`. Restarting VMs implicitly
  would kill running agents, so it is never done for you.
- User VMs are unchanged: their data-dir `policy.toml` is the whole policy.

For a VM that allows overlays:

- The overlay is the data-dir `policy.toml` the runtime verbs already
  write — seeded, on first edit, with a header that says what it is — and
  the effective policy is base ∪ overlay with the profile-merge
  semantics (ADR-0015): rules, blocklist entries and model aliases merge,
  duplicates skipped, the base winning an alias it declares. **The base
  owns the settings**: `[gateway]` and `[limits]` come from it alone, and
  an overlay that disagrees with either is a loud error at compose — a
  refused verb before any write, a failed load at `start` — never a
  silent override. The composed `version` is derived from the composed
  content (the base's own recipe), so `policy show` sees a running VM
  lag its source whichever side changed; it prints the base and the
  overlay as the split they are.
- **The stance is sealed at `start`:** the supervisor snapshots the
  definition's answer into the launch plan and reports it over the
  control socket (`status` carries `policy_mode`), and the runtime verbs
  gate *and compose* on that snapshot — so a flipped option reaches a
  running VM only through the `soda stop`/`soda start` that picks it up,
  the same never-touch-a-running-VM rule a shape change follows. `policy
  push` composes per the snapshot too.
- Through the overlay work `policy allow/revoke/block/unblock`, `policy
  edit`, `policy profile add` and the TUI's approvals (ADR-0021). The
  gateway/model/quota-mode verbs stay refused for every declared VM —
  the alias table's providers resolve from the host config only, and a
  base alias cannot be re-pointed in a read-only base — though overlay
  `[[models]]` (a profile may write them) merge additively like any
  other grant. `quota grant` keeps working (the ledger is state, not
  policy, ADR-0020).

*The deferred target, as it was written before it landed:* the data dir holds
the **overlay** — the same TOML format, written by the same comment-preserving
`PolicyFile` editor (ADR-0015), seeded with a header that says the base
comes from the host config. Effective policy = base ∪ overlay, merged with
the profile-merge semantics (ADR-0015): duplicates skipped, provenance kept
(`# from host config` / `# runtime`). Enforcement stays untouched —
deny-by-default, live `PolicySet` swaps (ADR-0006). **The base owns
settings; the overlay may only grant:** `[gateway] enabled` and the VM-wide
quota mode come from the base — `soda gateway enable` on a VM whose base
leaves the gateway off is refused, pointing at the host config — while
everything additive (`[[rules]]`, `[[blocklist]]`, `[[models]]` aliases,
per-alias `quota = "unlimited"`) works at runtime exactly as today, landing
in the overlay; `soda policy profile add` merges into the overlay too.
Quota grants stay in the ledger (ADR-0020): balances are state, not
policy, so the module never touches them.

### Providers

- `minnixsoda.providers.<name>` renders exactly the provider file ADR-0020
  defines, under `/etc/minnixsoda/providers/`. `auth` is `command` or `env` —
  **no option for a literal key exists**, so nothing tempts a credential into
  the store or the host config. `soda provider ls` marks provenance
  `host`/`user`.
- Lookup for a declared VM: the definitions root **only**, for now — the
  user-dir fallback is deliberately deferred until base ∪ overlay policy
  lands, so the host config is the whole source of truth for a declared
  VM's providers (a user-only name is missing for it). *Amended
  2026-12-23:* the overlay has landed without the fallback — a
  runtime-added alias would name a provider a declared VM cannot resolve,
  which is half of why the gateway/model verbs stay refused (the other
  half: a base alias cannot be re-pointed in a read-only base). User VMs
  keep using
  only their own dir (unchanged). Host-level commands (`soda provider
  ls|show|test`) apply the one precedence rule everywhere else: **the host
  definition wins, user files fill the gaps, state stays separate.**

### `autoStart`: a unit that drops to the user

- `autoStart` (default `false`) generates `systemd.services.minnixsoda-<vm>`:
  `User=`/`Group=` set by the unit's own `autoStart.user` option — the
  VM-level `user` this section originally read is gone. `ExecStart = soda
  start <vm> --foreground --net`, `Restart = on-failure`, and the usual
  NixOS service hardening short of what breaks userns/KVM. Every process —
  supervisor, cloud-hypervisor, passt, proxy, DNS — still runs unprivileged;
  the unit being system-level changes *who starts* the supervisor, not
  *what it can do*. This amends ADR-0010's "never a system-level unit":
  opt-in, per VM, and the only mechanism that starts at boot without
  enabling lingering for the user.
- `systemctl stop` sends SIGTERM, which the supervisor already turns into the
  clean ACPI power-off (ADR-0008); the unit's stop timeout must exceed the
  guest's shutdown grace period. `soda stop` keeps working through the
  control socket; systemd sees the exit.
- The module still does not manage users: that user must exist
  (`users.users`), and it does not add anyone to `kvm` — `soda preflight`
  (ADR-0010) still applies.

### What the module must not do

- No root at runtime, no setuid, no capabilities, no host firewall rules
  (ADR-0004 keeps all packet rules in the per-VM netns).
- No daemon and no always-running minnixsoda component (ADR-0007).
- No secrets in the store or `/etc`: provider files hold commands, policies
  hold hostnames.

### Testing

A NixOS test next to `persist-modes`/`inference-gateway` in `checks` (same
nested-KVM requirement): declare a VM via the module and assert that the
definition renders, first `start` materializes state, a base-blocked egress
stays blocked, an overlay grant works, a host-config change applies after a
restart, and `autoStart` boots the unit as the unprivileged user.

## Consequences

- **Positive:**
  - VMs become part of the host's declarative config: versioned, reviewable,
    reproducible; `nixos-rebuild` is the single entry point for shape changes.
  - The rootless architecture is untouched — the module is a renderer over
    the same files and the same supervisor; non-NixOS hosts are unaffected
    (ADR-0010's host-agnostic stance stands).
  - Declared and user VMs coexist, and every runtime workflow (allow, TUI,
    profiles, quotas) keeps working through the overlay. *Amended
    2026-12-23:* through the opt-in `allowRuntimeOverlays` overlay, and
    for quotas as grants — the gateway/model/quota-mode verbs stay
    refused (see the policy section).
  - The base policy is auditable next to the rest of the host and cannot be
    edited from inside a running session.
- **Negative / costs:**
  - A second authoring path to maintain: every new meta/policy/guest feature
    must be renderable from Nix options, and the module must track the CLI's
    file formats (drift between options and formats is a new bug class).
  - Base ∪ overlay is new machinery in policy loading and another concept to
    learn; `policy show` must make the split obvious.
  - `nixos-rebuild switch` does not apply to running VMs — surprising next
    to NixOS services; needs clear docs plus `soda policy push` for the live
    part.
  - `/etc/minnixsoda` is a second definitions root the CLI must scan and keep
    consistent with the data root.
- **Risks & open questions:**
  - Should `sshPort` be pinnable in the definition (declared ports vs the
    dynamic allocator)? Open.
  - Dotfile collections (ADR-0019) and guest `overlays` (mkGuest accepts
    them) are not yet renderable; deferred.
  - `/etc/minnixsoda` is world-readable like the rest of `/etc`. Definitions
    hold no secrets, but they do name where secrets live (`auth.command`).
    On multi-user hosts an admin may want 0750 — open.
  - A switch that garbage-collects the previous generation while a VM runs
    is fine (running artifacts stay open), but the build cache may vanish;
    the first `start` after a switch may rebuild the guest. Acceptable.
  - Whether to offer eager guest builds at switch time (pre-built kernel +
    erofs store in the host closure) for instant starts — deferred; it would
    make `nixos-rebuild` build guest closures.
  - A Home Manager variant rendering the same definitions into a single
    user's XDG dirs (no `/etc`, no units) is a natural follow-on; the
    definition format is shared.

## Alternatives considered

- **Render into the user's XDG dirs at activation** (root writes user files) —
  closest to today's layout, but root writing into user homes fights the
  "never overwrite user edits" rule (ADR-0012), needs permission/umask
  juggling, races running VMs, and gets messy with multiple users. Rejected:
  the store + `/etc` symlink is atomic and read-only by construction, which
  is exactly the declarative property we want.
- **Full host management à la microvm.nix** (root-owned system services,
  host-built images, host networking) — rejected: it abandons the rootless
  posture (ADR-0001/0010) and the per-user netns/passt enforcement
  (ADR-0003/0004), and forks the runtime into a privileged variant.
- **A minnixsoda daemon the module manages** — rejected (ADR-0007): an always-on
  component with a bigger blast radius. Per-VM supervisors already exist, and
  the unit model starts exactly those.
- **Snapshot semantics** — materialize the definition once at first start,
  then treat the VM as user-owned (like ADR-0012's inputs and ADR-0015's
  profile merges). Rejected as *the* semantics: host-config changes would
  silently never reach existing VMs, which is invisible drift — the thing
  declarative config exists to prevent. It remains the documented behavior
  for user VMs.
- **Home Manager module instead of a NixOS module** — fits a single-user,
  fully user-space setup, but has no boot-time start without lingering and
  no answer for multi-user hosts, and the ask is host configuration.
  Deferred as a follow-on sharing the definition format.
- **A documented `soda create` script in the host config** — imperative calls
  drift, cannot express policy or gateway cleanly, and are not atomic.
  Rejected.
