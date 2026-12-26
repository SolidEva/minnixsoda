# ADR-0023: Guarded git sync commands — `soda git push` / `soda git pull`

- **Status:** Proposed
- **Date:** 2026-12-23
- **Deciders:** Project team
- **Supersedes / Superseded by:** Amends [ADR-0013](0013-git-sync.md)
  (git-native sync); reuses the SSH identity and remote plumbing of
  [ADR-0011](0011-ssh-and-sync.md)

## Context

ADR-0013 made the host's own git treat a VM as a plain remote: `soda
git-remote <vm>` configures an `ext::` remote routed through minnixsoda's
hardened SSH identity, and the user then runs **unwrapped** `git push <vm>` /
`git pull <vm>`. Pushes land in the guest as `host/<branch>` remote-tracking
refs, and integration with the guest's checkout is left to the user inside
the VM (`git merge host/<branch>`).

That workflow works, but it leaves two sharp edges:

- **Nothing guards the boundaries.** An unwrapped `git push` happily moves
  whatever is committed — including merge commits that fold in uncommitted
  guest state from earlier `sync-vm` runs — and an unwrapped `git pull` can
  silently overwrite host files. The failure mode that motivated this ADR:
  rsync sync (ADR-0011) copies `.git` wholesale, so a guest's committed
  history lands on the host as *uncommitted changes* in the working tree, and
  the next unwrapped push/pull carries that confusion across the boundary in
  either direction.
- **The `host/*` indirection is ceremony.** The common case is "move branch
  X between the host checkout and the guest work dir"; making the user push,
  then ssh in, then merge, then push back is friction the tool can absorb —
  safely.

ADR-0013 explicitly rejected a minnixsoda-wrapped push/pull on the grounds
that git's own non-fast-forward and `updateInstead` refusals are a strictly
stronger safety property than a wrapper could be. That reasoning holds for
*what git itself enforces*, but it says nothing about the *preconditions*
git cannot see: whether the host tree is clean, whether the guest tree is
clean, whether the branch being synced is the one checked out on either side,
and whether guest commits exist that the host would clobber. Those are exactly
the checks a wrapper can add — and they are the ones that matter in practice.

## Decision

Add two guarded, git-native sync commands on top of ADR-0013's remote:
**`soda git push <vm> [branch]`** and **`soda git pull <vm> [branch]`**. They
reuse the existing `ext::` remote and `git-proxy` transport verbatim; nothing
new is invented on the wire. *Amended 2026-12-24:* originally spelled `soda
git-push` / `soda git-pull`, the commands are now a `git` subcommand group,
the way git itself spells them. Unwrapped `git push`/`git pull`
against the same remote keep working exactly as ADR-0013 describes — the
commands are additive, not a replacement.

`soda git push <vm> [branch]` syncs the host's checked-out branch *into* the
guest's working tree, and `soda git pull <vm> [branch]` syncs the guest's
branch *into* the host checkout. Both refuse on uncommitted changes on either
side; only committed history crosses the boundary. The branch argument defaults
to the host's current branch.

## Details

### Preconditions (the checks git cannot make)

Both commands, before any transfer:

- The **host** working tree is clean (`git status --porcelain` empty) and not
  in detached HEAD — uncommitted host changes must never land in the guest as
  if committed.
- The **guest** work dir is an initialized git repo (`minnixsoda-git-init`,
  ADR-0013) with a clean working tree — a hostile or messy guest must not be
  able to silently trash the host, and a dirty guest must not be overwritten.
  *Amended 2026-12-24:* `git push` initializes the work dir itself when it
  isn't a repo yet — the boot-time `minnixsoda-git-init` is a convenience,
  not a precondition of the first push.
- For `git push`, the branch being synced is the one checked out on the host
  (the guest's `updateInstead` semantics make this the natural unit).

### Push: `refs/heads/<branch>`, not `host/*`

`git push` pushes the host's branch into the guest's
`refs/heads/<branch>` — an explicit refspec
(`+refs/heads/<branch>:refs/heads/<branch>`), *not* the pinned
`remote.<vm>.push` mirror refspec. The guest's `updateInstead` (ADR-0013)
checks the branch out in place, so after a push the guest's working tree
matches the host's, with no in-VM merge step. This amends ADR-0013's
"push lands in `host/*`" for the **wrapped** path only: a bare, unwrapped
`git push <vm>` still uses the `host/*` mirror refspec and behaves exactly as
ADR-0013 specifies.

Before pushing, `git push` checks whether the guest has commits on the branch
that the host doesn't (via `ls-remote`, no transfer). Pulling them into the
host rewrites the host's checked-out branch, so it happens asked-for, never
automatically: the push reports how many commits the guest has ahead and
asks; answered yes, they are fetched into `refs/remotes/<vm>/<branch>` and
merged (`--allow-unrelated-histories`, since the host and guest repos start
as two independent `git init`s). If the merge doesn't apply cleanly — the
guest's history was rebased or rewritten — it falls back to rebasing the
host's commits onto the guest's, which always yields a fast-forwardable
result. Conflicts at any point leave git's own markers in the host working
tree and a message telling the user to resolve and re-run; nothing is ever
auto-discarded.
*Amended 2026-12-24:* the fold-in used to be automatic; a push without a
terminal to answer on now refuses and points at `soda git pull` instead.
`--force` takes the other door: it skips the question and overwrites the
guest's branch with the host's as-is — the sync refspec is forced, so the
guest's commits the host doesn't have are discarded from it (the push says
so before it does).

The push that follows is then a fast-forward by construction (or a wholesale
replacement under `--force`), and the guest's `updateInstead` refuses cleanly
if its checkout somehow isn't what the preconditions said it was.

A guest repo with no commits yet (a fresh `minnixsoda-git-init`, or the init
the amended precondition above performs) has its unborn HEAD on git's
default branch name — rarely the host's — and `updateInstead` checks out
only the checked-out branch: `git push` points the guest's HEAD at the
branch being pushed first, so a first push lands in the work tree instead
of quietly creating a ref beside an empty checkout.

### Pull: create-or-sync the matching branch

`git pull` fetches the guest's `refs/heads/<branch>` into
`refs/remotes/<vm>/<branch>` (a per-invocation refspec; no stored fetch
config, so the `host/*` mirror semantics of ADR-0013 are untouched). If the
host has no such branch, it checks one out at the fetched tip. Otherwise it
fast-forwards the host branch — or, when the host has commits the guest
doesn't, merges the guest's in, keeping the host's work. The mirror image of
`git push`, with the same clean-tree refusal.

### What stays unwrapped

ADR-0013's core insight is untouched: the remote is still plain git, the
transport is still `ext::` + hardened SSH, and unwrapped `git push`/`git pull`
against the remote still work. `soda git-remote` remains the command that
configures (and re-points, with `--force`) the remote; `git push`/`git pull`
call the same idempotent setup internally, so a fresh repo needs no separate
`git-remote` step.

*Amended 2026-12-26:* the `soda git-remote` command has been removed; the
`git push`/`git pull` commands perform that idempotent remote setup
(including the `--force` repoint of a foreign remote) themselves, so there
is no separate configuration command anymore.

## Consequences

- **Positive:** The common "move a branch between host and guest" case is one
  command with safe, checked preconditions; guest commits are never silently
  clobbered by a host push (they are pulled in only after asking, or
  discarded by an explicit `--force`); host commits are never silently
  clobbered by a guest pull; the rsync-induced "guest history as
  uncommitted host changes" confusion has a clean answer (`git pull` refuses
  on the dirty tree and the user resolves it with plain git).
- **Negative / costs:** Two more commands to document alongside the unwrapped
  flow; `git push`'s merge/rebase integration can produce conflict markers in
  the host tree that the user must resolve (by design — auto-resolution is
  exactly what this ADR refuses to do).
- **Risks & open questions:** *Needs live verification on KVM*: a push into a
  fresh VM whose `minnixsoda-git-init` has not yet run; a push after the guest
  rebased its branch (the rebase fallback path); concurrent `sync-vm`/
  `sync-host` (rsync) use interleaved with `git push`/`git pull` — the
  rsync path can still copy `.git` wholesale and re-introduce the confusion
  this ADR guards against, so the two transports remain mutually exclusive
  per repo in practice.

## Alternatives considered

- **Keep only unwrapped `git push`/`git pull` (ADR-0013 as written)** —
  rejected: it cannot enforce the clean-tree, branch-match, and
  ask-before-overwriting preconditions that make the sync safe in the
  presence of rsync-copied `.git` dirs and in-VM agents that commit. The
  guards are the point.
- **A confirm/dry-run layer mirroring `sync-host` (ADR-0011)** — rejected:
  the sync moves commits, not raw files, and every destructive path ends in
  git's own conflict markers or a refusal; an interactive file-list prompt
  would add friction without adding safety. (The one question a push does
  ask — see the amendment above — guards a rewrite of the host's checked-out
  branch, not the transfer itself.)
- **Auto-resolving conflicts (merge or rebase, pick one)** — rejected: a
  wrapper that silently decides how two sides' history reconciles is exactly
  the "silently trashes something" failure mode; conflicts are surfaced with
  git's own tooling and left to the user.
- **Making `git pull` fast-forward-only** — rejected: the host routinely has
  commits the guest doesn't (the host is where work starts); refusing there
  would force a manual merge every time, which is the friction this ADR
  exists to absorb.