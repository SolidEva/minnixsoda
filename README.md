# minnixsoda

![minnixsoda](./assets/logo.png)

> logo by https://github.com/sourpup

microVMs for agents, analyses and experiments powered by NixOS

![minnixsoda tui](./docs/assets/tui.gif)

- run multiple VMs on a single host
- fully filtered traffic egress using policies and profiles
- ssh access
- an inference gateway: LLM providers without API keys in the VM, with token quotas
- file transfer via rsync or git
- ephemeral, home-persisted or full-persisted VMs
- disk, memory and CPU cores are configurable
- fully declarative configuration

## Threat model

minnixsoda is created for coding agents but can be used to execute arbitrary untrusted applications.

Its threat model assumes that the whole guest system is untrusted and thus all network access
must be fully controlled by policies.
A minnixsoda VM has its own data disks. Data is copied into these disks and from them intentionally
as the VM itself is regarded untrusted. That way, a VM cannot, by accident, delete the content
of a folder that has been mounted using e.g. virtiofs.

A guiding idea is that the guest application itself can be run as `root` without compromising
the host.

## Requirements

* Linux only, WSL might work
* KVM enabled, available to your user (part of group `kvm`)
* Nix daemon installed
* User + Network Namespaces enabled
* for one running VM, at least 8GiB Disk and 2 GiB RAM

## Installation

### With lon (or npins, or similar)

```
lon add github solideva/minnixsoda
```

```nix
{ pkgs, ... }:
let
  minnixsoda = pkgs.callPackage "${sources.minnixsoda}/nix/package.nix" {};
in
{
  imports = [
    "${sources.minnixsoda}/nix/nixos-module.nix"
  ]
  environment.systemPackages = [ minnixsoda ];
}
```

### With flakes

```nix
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.minnixsoda.url = "github:solideva/minnixsoda";

  outputs =
    { nixpkgs, minnixsoda, ... }:
    {
      nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
        modules = [
          (
            { pkgs, ... }:
            {
              modules = [
                minnixsoda.nixosModules.default
              ]
              nixpkgs.overlays = [ minnixsoda.overlays.default ];
              environment.systemPackages = [ pkgs.minnixsoda ];
            }
          )
        ];
      };
    };
}
```


## Architecture

The architecture of minnixsoda tries to keep the trusted computing base (TCB) as minimal as possible.
Instead of trying to lock in applications using namespaces, seccomp, landlocks etc. it creates
a dedicated virtual machine around the Kernel-based Virtual Machine (KVM) using [Cloud Hypervisor](https://www.cloudhypervisor.org/).
Cloud Hypervisor has been chosen as it is written in the Rust language. It only has a limited amount
of device options, does not support emulation and in general does not have much legacy debt.
For networking, each VM gets its own [passt](https://passt.top/passt/about/) instance.
The hypervisor together with the passt instance is executed in a dedicated user networking namespace
from which traffic is routed out using `TPROXY` nftables commands to a final proxy (again, per VM)
running in the host. This combination makes minnixsoda a 100% user-space solution without needing
to modify the host (no tun/tap interfaces, `CAP_NET_ADMIN`, custom firewall chains)!

![minnixsoda architecture](./docs/assets/architecture.png)

## Getting Started

### Check requirements

```
$ soda preflight
soda preflight — host prerequisites

[ ok ] KVM      /dev/kvm present and read/write
[ ok ] userns   unprivileged user + network namespaces work
[info] cloud-hypervisor found at /nix/store/gr6sc7kmn3px300rxh9z0b2x72gqbvvl-cloud-hypervisor-53.0/bin/cloud-hypervisor
[info] passt            found at /nix/store/dbnaxh8gphmb5pymv0593c29hrnhpzzx-passt-2026_07_16.090d739/bin/passt
[info] mkfs.erofs       found at /nix/store/asjwb24mfm7758yl7qmn44svfk0a2kaj-erofs-utils-1.9.4/bin/mkfs.erofs
[info] ssh-keygen       found at /nix/store/ggcm0s524bsly3qc7kww945qs7003psf-openssh-10.5p1/bin/ssh-keygen
[info] ssh              found at /nix/store/ggcm0s524bsly3qc7kww945qs7003psf-openssh-10.5p1/bin/ssh
[info] rsync            found at /nix/store/cnfiwpp8b21al55xsa07m5ca74fbdify-rsync-3.5.0/bin/rsync

[ ok ] all required checks passed.
```

### Configuring a VM and Gateway

Vms can be defined in the host configuration using the nixos module.
If you are on a system where you can use nixos modules (like NixOS or nix-darwin),
this is the recommended way to configure minnixsoda VMs.

```
  minnixsoda = {
    # see nix/nixos-module.nix for all available options
    vms = {
      # A vm configured with some basic tools
      # NOTE: vms are not restarted on nixos rebuild
      # following a configuration change, you must `soda stop` and `soda start`
      examplevm = {
        cpus = 12;
        mem = "12G";
        disk = "100G";
        homeDisk = "10G";
        persist = "full";

        # pin the vms nixpkgs to the same as the host, or to some
        # other nixpkgs
        nixpkgs = sources.nixpkgs-unstable;

        packages = [
          pkgs.helix
          pkgs.coreutils
          pkgs.bashInteractive
        ];

        extraConfig = {
          # since the vm configuration.nix is
          # just a normal configuration.nix, you can import other modules
          imports = [ ./mynixosmodule.nix ];
          programs.git.enable = true;
        };

        # network egress policy rules
        policy = {
          # NOTE: rules *cannot* be modified or extended at vm runtime unless
          # allowRuntimeOverlays = true (see "Runtime policy overlays");
          # without it, allowing/disallowing a domain requires a host rebuild,
          # followed by a vm stop/start (or soda policy push)
          # allowRuntimeOverlays = true
          rules = [
            {
              kind = "domain";
              name = "github.com";
              ports = "443";
            }
          ];
        };

        # give the vm access to the llm gateway, which is how
        # minnixsoda proxies requests to llm providers
        # and keeps secrets out of the vm
        gateway = {
          enable = true;
          # sets no quote for any model this vm uses
          # per model quotas can also be applied
          quota = "unlimited";
          models = [
            {
              alias = "default";
              provider = "bigprovider";
              model = "glm-latest";
            }
          ];
        };
      };
    };

    providers = {
      bigprovider = {
        api = "openai";
        baseUrl = "http://someprovider.com/v1";
        auth = {
          command = [
            "cat"
            "/home/eva/.config/llm/providerauthkey"
          ];
        };
      };
    };
  };

```

After your nixos rebuild, ensure your provider configuration is correct and auth is working
```
❱ soda provider test bigprovider
# if you run into issues, ensure your provider is available under
# soda provider ls
```

Next list the available vm definitions
```
❱ soda ls
NAME             CPUS      MEM     DISK  PERSIST  SOURCE         STATE
examplevm          12      12G     100G  full     declared       never started
```

Start your VM

```
❱ soda start examplevm --net
starting VM 'examplevm' in the background…
  …still starting (building the guest can take a while on first run)
VM 'examplevm' is up (supervisor pid 144803, 16s).
  ssh:  soda ssh examplevm
  stop: soda stop examplevm
  log:  /run/user/1000/minnixsoda/examplevm/supervisor.log
```
An instance of a declared vm is owned by the user that started it.
The guest disks and other runtime files are stored
in the users `~/.local/share/minnixsoda`

Access it via ssh
```
❱ soda ssh examplevm
```

Start the TUI in another terminal to view network egress and inference usage

```
❱ soda tui examplevm
```

![minnixsoda](./docs/assets/tui_empty.png)

Inside the VM you can now query the inference API:

```
$ curl http://inference.minnixsoda.internal/v1/models
{"data":[{"created":0,"id":"default","object":"model","owned_by":"minnixsoda"}],"object":"list"}
```
Query it

```
curl http://inference.minnixsoda.internal/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "default",
    "messages": [{"role": "user", "content": "Say hi"}],
    "stream": false
  }'
```

You now have a functional minnixsoda vm!

## Additional Usage

### Runtime policy overlays

A vm declared in the host config has its egress policy from
`minnixsoda.vms.<name>.policy`.

With
```nix
policy.allowRuntimeOverlays = true;
```

`soda tui <vm>` (or the `soda policy` subcommands) can be used
to add new rules to the vms egress policy by adding to an overlay in the users data dir
(`~/.local/share/minnixsoda/<vm>/policy.toml`). The effective policy
is the union of the base & overlay. The overlay cannot remove rules in the base policy.
`soda policy show` prints the base and the overlay.

Changing this setting requires a vm restart.

### Pi model config

For pi, the config looks like this

```json
{
  "providers": {
    "mistral": {
      "baseUrl": "http://inference.minnixsoda.internal",
      "api": "openai",
      "apiKey": "minnixsoda"
    }
  }
}
```

or like this

```json
{
  "providers": {
    "localhost": {
      "baseUrl": "http://inference.minnixsoda.internal/v1",
      "api": "openai-completions",
      "apiKey": "minnixsoda",
      "models": [
        {
          "id": "qwen3.8:27b",
          "reasoning": true,
          "compat": {
            "supportsDeveloperRole": false,
            "supportsReasoningEffort": true,
            "thinkingFormat": "reasoning_effort"
          },
          "thinkingLevelMap": {
            "off": "none",
            "minimal": "low",
            "low": "low",
            "medium": "medium",
            "high": "high",
            "xhigh": "xhigh",
            "max": "max"
          }
        }
      ]
    }
  }
}
```

### syncing projects with git

Use `soda git push <vm> (branch name)` and `soda git pull <vm> (branch name)` to sync a repo between the host and a guest using git.

`soda git push <vm> (branch name)` pushes the specified branch in the current git repo to
the guest vms `/var/work/project` directory. If you omit the branch name, then the
current branch is used. If the repo does not yet exist on the guest, `soda` initializes
it.

```
❱ soda git push examplevm
initialized the guest work dir /var/work/project as a git repo (branch 'git_sync')
git push: pushing 'git_sync' -> examplevm:/var/work/project
Enumerating objects: 1466, done.
Counting objects: 100% (1466/1466), done.
Delta compression using up to 32 threads
Compressing objects: 100% (957/957), done.
Writing objects: 100% (1466/1466), 2.02 MiB | 69.10 MiB/s, done.
Total 1466 (delta 915), reused 793 (delta 488), pack-reused 0 (from 0)
remote: Resolving deltas: 100% (915/915), done.
To ext::soda git-proxy examplevm --user root %S
 * [new branch]      git_sync -> git_sync
in sync: examplevm's checkout now matches host 'git_sync'
```

`soda git pull <vm> (branch name)` does the opposite and pulls changes from the guest vm into
the git repo on the host. Host changes are not overwritten without user consent.

```
❱ soda git pull examplevm
remote: Enumerating objects: 5, done.
remote: Counting objects: 100% (5/5), done.
remote: Compressing objects: 100% (3/3), done.
remote: Total 3 (delta 2), reused 0 (delta 0), pack-reused 0 (from 0)
Unpacking objects: 100% (3/3), 268 bytes | 268.00 KiB/s, done.
From ext::soda git-proxy examplevm --user root %S
   1300bd2..2f341d6  main       -> examplevm/main
git pull: fetched 'main' from examplevm
Updating 1300bd2..2f341d6
Fast-forward
 README.md | 2 ++
 1 file changed, 2 insertions(+)
in sync: host 'main' matches examplevm
```

### rsync / file copy

Inside your project folder, do

```
$ soda sync-vm examplevm
sync-vm: pushing ./ -> root@127.0.0.1:/var/work/project/
```

to copy the whole folder to the vm. You may exclude parts using `--exclude`.

Once you are done, copy `/var/work/project` back to the host:

```
$ soda sync-host examplevm
sync-host: pulling root@127.0.0.1:/var/work/project/ -> ./  (host files may be overwritten)
2 path(s) would change:
    ./
    README.md
Pull? [a]ll / [i]nteractive / [N]o:
```

You can also copy individual files:

```
$ soda cp README.md examplevm:/tmp/.
```

You may use tab-completion for `soda cp`.

Pay attention when using `rsync` to sync a `git` repository it may contain
hostile [git hooks](https://git-scm.com/book/en/v2/Customizing-Git-Git-Hooks).

`soda sync-vm` and `soda sync-host` both skip files your `.gitignore`
matches, in both directions. The rules are always read from the host side — a
pull is filtered by your host `.gitignore`, by design. Use
`--dont-use-gitignore` to sync them anyway.


### Stopping a VM

```
$ soda stop examplevm
```

Depending on the persistence settings, this will delete the root disk or all disk,
leaving at least the configuration and policy.

### Removing a VM

```
$ soda rm examplevm
```

removing a declared vm will wipe the disks, and runtime config from
the users `~/.local/share/minnixsoda`

## Manual VM configuration aka "user" VMs

Using minnixsoda this way is discouraged. Please use the nixos module instead if possible.

First we create the VM

```
$ soda create --disk 8G --cpus 12 --mem 4G --persist home examplevm
using existing guest input at /home/max/.config/minnixsoda/shared
wrote /home/max/.config/minnixsoda/guests/examplevm/configuration.nix (imports the shared guest input)
guest for 'examplevm' -> /home/max/.config/minnixsoda/guests/examplevm
wrote /home/max/.local/share/minnixsoda/examplevm/meta.toml (ssh port 3530)
wrote /home/max/.local/share/minnixsoda/examplevm/policy.toml (deny-by-default)
provisioned /home/max/.local/share/minnixsoda/examplevm/home.img (1G, sparse)
created VM 'examplevm' (12 vCPU, 4G RAM, 8G scratch data + 1G kept home disk; persist = home).
```

You will find the guest NixOS config here:

```
~/.config/minnixsoda/guests/examplevm/configuration.nix
```

Use it to add packages and enable services for this VM only. For global settings,
edit `~/.config/minnixsoda/shared/configuration.nix`. Have a look at this file
if you want to use agents that ship with [llm-agents.nix](https://github.com/numtide/llm-agents.nix).

The resource limits of the VM can be found in its `meta.toml`. Should you want to
increase memory or vCPUs later, you can edit this file while the VM is stopped.
Lastly, the `policy.toml` contains all rules for network egress and filtering along
with the inference gateway settings.

In the example above, the VM only persists the `/root` directory of the VM. That allows
you to keep config files and application state but throw away all other state.
This makes it possible to create more VMs as each only takes max. ~ 1 GiB of storage
when stopped. They will only take more storage while running.


### Updating "user" VMs

When creating a `minnixsoda` VM for the first time, it will copy the current `npins`
sources. After that you will need to update these yourself. This also allows you
to create completely custom NixOS guests instead of needing to live with opinionated
vendor settings.

In `~/.config/minnixsoda/shared` run

```
$ npins update nixpkgs
```
to update the nixpkgs source that is used for building all VMs.
Check out [npins](https://github.com/andir/npins) for more options.

### Inference gateway

Define a provider once per host, in
`$XDG_CONFIG_HOME/minnixsoda/providers/<name>.toml`. It names where the key comes
from, never the key itself:

```toml
api = "mistral"                     # openai | mistral | ollama
base_url = "https://api.mistral.ai/v1"
auth = { command = ["pass", "show", "llm/mistral"] }
```

Check it, and see which models it offers (this costs no tokens):

```sh
$ soda provider test mistral
```

Then, for a VM:

```sh
$ soda gateway enable --vm examplevm
$ soda policy allow service inference --vm examplevm  # lets the guest reach it
$ soda model add zai-glm-5-3 mistral/zai-glm-5-3 --vm examplevm
$ soda quota grant zai-glm-5-3 --vm examplevm 100k # or: soda quota unlimited big
$ soda quota show --vm examplevm
```

Inside the VM you can now query the inference API:

```
$ curl http://inference.minnixsoda.internal/v1/models
{"data":[{"created":0,"id":"zai-glm-5-3","object":"model","owned_by":"minnixsoda"}],"object":"list"}
```
Query it

```
curl http://inference.minnixsoda.internal/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "zai-glm-5-3",
    "messages": [{"role": "user", "content": "Say hi"}],
    "stream": false
  }'
```

### Profile

To reuse a setup, put it in a profile
(`$XDG_CONFIG_HOME/minnixsoda/profiles/mistral-gw.toml`) and apply it with
`soda create vm2 --profiles mistral-gw` or `soda policy profile add mistral-gw`:

```toml
description = "Mistral through the inference gateway"

[gateway]
enabled = true

[[rules]]
kind = "service"
name = "inference"

[[models]]
alias = "big"
provider = "mistral"
model = "mistral-large-latest"
initial_quota = 1000000
```

### Guest config

In the guest, point clients at the gateway with any placeholder key:

```sh
export OPENAI_BASE_URL=http://inference.minnixsoda.internal/v1 OPENAI_API_KEY=minnixsoda
export OLLAMA_HOST=http://inference.minnixsoda.internal
```

The guest sees only its aliases (`big` above) and can't reach other models.
When a quota runs out, requests fail with an error that names the
`soda quota grant` command to run.

## Shell completion

The nix package installs completions for bash, zsh and fish. They complete
VM, profile and dotfile collection names as well as subcommands and flags.
Using tab completion with `soda cp` suggests remote and local files.
Without the package, load them from your shell's startup file:

```sh
source <(COMPLETE=bash soda)   # ~/.bashrc
source <(COMPLETE=zsh soda)    # ~/.zshrc
COMPLETE=fish soda | source    # ~/.config/fish/config.fish
```

## Influences

- https://github.com/mguentner/minnixsoda (what minnixsoda forked from! <3)
- https://github.com/finbarr/yolobox
- https://github.com/illustris/cogbox
- https://github.com/microvm-nix/microvm.nix

*There are [many sandboxes](https://pleasedonotescape.com/)*

## Transparency

Built mostly using agents. Human facing content (documentation, TUI) was written and edited by an human.

## License

MIT
