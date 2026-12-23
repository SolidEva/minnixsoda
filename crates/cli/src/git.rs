//! Git-native host↔guest sync (ADR-0013, ADR-0023): the host's own `git`
//! treats a VM as a plain remote via git's `ext::` helper, routed through the
//! same hardened SSH identity as `soda ssh`/sync (ADR-0011). `soda git-remote`
//! configures the remote; `soda git push`/`soda git pull` are the guarded
//! sync commands that move a branch between the host checkout and the guest
//! work dir without ever mixing uncommitted state across the boundary. A
//! guest work dir that isn't a git repo yet is initialized by `git push`
//! itself — the boot-time `minnixsoda-git-init` is a convenience, not a
//! precondition.
//!
//! The sync flow itself is exercised end-to-end (real git repos on both
//! "sides", a fake `ssh` standing in for the VM) by `tests/git_sync.rs`.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;

use minnixsoda_common::git::{git_bin, remote_ext_url, sync_push_refspec, validate_branch};
use minnixsoda_common::ssh::{hardened_ssh_opts, ssh_bin, tool_key_path, SshEndpoint};

/// Service names the proxy will exec on the guest. Defensive allowlist: the
/// service string is the one piece of this command line not authored by
/// minnixsoda itself (git supplies it).
const ALLOWED_SERVICES: [&str; 2] = ["git-upload-pack", "git-receive-pack"];

/// `soda git-proxy`: build the ssh argv and `exec()` it — git-remote-ext
/// has already wired this process's stdio straight to the local `git`
/// process, so exec splices it into the ssh session (same pattern as
/// `ssh::run`).
pub fn git_proxy(vm: &str, user: &str, service: &str) -> anyhow::Result<()> {
    if !ALLOWED_SERVICES.contains(&service) {
        anyhow::bail!("refusing unknown git service '{service}'");
    }
    let ep = resolve_endpoint(vm)?;
    let argv = build_proxy_argv(vm, &ep, user, service);

    // exec: hand stdio entirely to ssh, which carries the git pack protocol.
    // Returns only on failure to launch; a successful exec never returns.
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    let err = cmd.exec();
    Err(anyhow::anyhow!(
        "running {}: {err}",
        argv[0].to_string_lossy()
    ))
}

/// The tool SSH key must exist (generated on first `soda start`/`ssh`), and
/// the VM's live endpoint must be published (the VM is running with its
/// network forward up). Shared by every host→guest command here.
fn resolve_endpoint(vm: &str) -> anyhow::Result<SshEndpoint> {
    let key = tool_key_path();
    if !key.exists() {
        anyhow::bail!(
            "tool SSH key {} is missing — start the VM once so it is generated",
            key.display()
        );
    }
    Ok(SshEndpoint::load(vm)?)
}

/// Pure ssh argv for the proxy (unit-tested, mirrors `ssh.rs::build_argv`):
/// hardened opts + live endpoint, then `<service> <guest work dir>` as the
/// remote command.
fn build_proxy_argv(vm: &str, ep: &SshEndpoint, user: &str, service: &str) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![ssh_bin()];
    argv.extend(hardened_ssh_opts(vm));
    argv.push("-p".into());
    argv.push(ep.port.to_string().into());
    argv.push(format!("{user}@{}", ep.host).into());
    argv.push(service.into());
    argv.push(crate::sync::remote_dir().into());
    argv
}

/// `soda git-remote`: configure (add/repoint) or remove the cwd repo's
/// `<vm>` remote. Idempotent — see `plan_remote_write`.
pub fn git_remote(vm: &str, user: &str, force: bool, remove: bool) -> anyhow::Result<()> {
    if remove {
        run_git(&["remote", "remove", vm])?;
        println!("removed remote '{vm}'");
        return Ok(());
    }
    let existing = current_remote_url(vm)?;
    let already = existing.as_deref() == Some(remote_ext_url(vm, user).as_str());
    ensure_remote(vm, user, force)?;
    if already {
        println!("remote '{vm}' already configured for minnixsoda");
    } else {
        println!(
            "added remote '{vm}' -> {}\n\
             now: soda git push {vm} [branch] / soda git pull {vm} [branch]",
            remote_ext_url(vm, user)
        );
    }
    Ok(())
}

/// Make sure the cwd repo's `<vm>` remote is configured the way
/// minnixsoda wants it (the `ext::` URL, the push refspec, the `ext`
/// transport opt-in) — the shared setup behind `git-remote` and the
/// `git push`/`git pull` sync commands. `force` repoints a non-minnixsoda
/// remote of the same name; without it, that is an error. Idempotent.
pub fn ensure_remote(vm: &str, user: &str, force: bool) -> anyhow::Result<()> {
    let desired = remote_ext_url(vm, user);
    let existing = current_remote_url(vm)?;
    match plan_remote_write(existing.as_deref(), &desired, force) {
        RemoteAction::NoOp => {}
        RemoteAction::Add => {
            run_git(&["remote", "add", vm, &desired])?;
        }
        RemoteAction::Overwrite => {
            run_git(&["remote", "set-url", vm, &desired])?;
        }
        RemoteAction::Refuse(url) => anyhow::bail!(
            "remote '{vm}' already exists ({url}) and isn't minnixsoda's — pass --force to repoint it"
        ),
    }
    // The sync commands push the branch into the guest's `refs/heads/*`
    // explicitly (ADR-0023), but the pinned push refspec keeps bare,
    // unwrapped `git push <vm>` out of trouble too: the host's other
    // branches land as `host/*` mirror refs the guest never checks out.
    set_host_push_refspec(vm)?;
    allow_ext_protocol()
}

// ---------------------------------------------------------------------------
// `soda git push` / `soda git pull` — the guarded sync commands (ADR-0023).
// ---------------------------------------------------------------------------

/// Options shared by the two sync commands.
pub struct SyncCmdArgs {
    pub vm: String,
    pub user: String,
    pub branch: String,
    /// push: overwrite the guest's branch with the host's, discarding guest
    /// commits it doesn't have. Both commands: repoint a foreign remote of
    /// the same name (see [`ensure_remote`]).
    pub force: bool,
}

/// The guest work dir as one shell-quoted word (the ssh command line is
/// parsed by the guest's shell). Pure.
pub fn guest_dir_script() -> String {
    sh_quote(&crate::sync::remote_dir())
}

/// One word quoted for the guest's shell: single-quoted, with any embedded
/// `'` escaped the POSIX way (`'\''`). Between single quotes nothing expands,
/// splits, or executes — which is what makes it safe to splice user-typed
/// *branch names* into these command lines: git accepts `;`, `'`, `$`, `{`…
/// in ref names, and [`validate_branch`] mirrors git's rules rather than
/// tightening them. Pure.
fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Build the argv of an ssh command running `script` in the guest's work dir
/// under `user`. The dir is created if missing — the boot-time
/// `minnixsoda-git-init` normally has it, but a boot that hasn't run it (or
/// an older guest) must not die as a bare `cd: can't cd to …` before the
/// sync's own not-a-repo handling can say its piece. Pure (unit-tested).
pub fn build_guest_cmd_argv(vm: &str, ep: &SshEndpoint, user: &str, script: &str) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![ssh_bin()];
    argv.extend(hardened_ssh_opts(vm));
    argv.push("-p".into());
    argv.push(ep.port.to_string().into());
    argv.push(format!("{user}@{}", ep.host).into());
    let dir = guest_dir_script();
    argv.push(format!("mkdir -p {dir} && cd {dir} && {script}").into());
    argv
}

/// Run `script` in the guest's work dir over the hardened ssh identity,
/// capturing stdout and inheriting stderr. `Ok(None)` when the guest reports
/// it is not in a git repo (git exits 128 with "not a git repository");
/// anything else non-zero is an error carrying git's stderr.
fn guest_script(vm: &str, user: &str, script: &str) -> anyhow::Result<Option<String>> {
    let ep = resolve_endpoint(vm)?;
    let argv = build_guest_cmd_argv(vm, &ep, user, script);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    let out = cmd
        .output()
        .map_err(|e| anyhow::anyhow!("running ssh: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        let msg = stderr.trim();
        if msg.contains("not a git repository") {
            return Ok(None);
        }
        anyhow::bail!("guest git command failed: {msg}");
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// The guest's sync state: whether its work tree is dirty (a non-empty
/// `git status --porcelain`) and whether its HEAD is still *unborn* — a
/// repo fresh from `git init`/`minnixsoda-git-init` with no commits yet.
struct GuestState {
    dirty: bool,
    unborn_head: bool,
}

/// Marker the guest-state script echoes for an unborn HEAD. `git status
/// --porcelain` lines always start with a two-letter status code and a
/// space, so a bare word can never collide with them.
const UNBORN_MARKER: &str = "@unborn";

/// The guest's state in one ssh round trip. `git rev-parse --git-dir` (not
/// `rev-parse HEAD`) is the repo probe: it succeeds on the empty,
/// unborn-HEAD repo a fresh `git init` leaves behind, where
/// `git rev-parse HEAD` dies with "ambiguous argument 'HEAD'" — the crash
/// this probe replaced. The same trip re-asserts `updateInstead` (an
/// interleaved `sync-vm` rsyncs the host's `.git/config` over the guest's
/// and wipes it, ADR-0013; the boot-time init re-asserts it every boot the
/// same way), reports whether HEAD resolves (an empty repo's doesn't), and
/// collects `git status --porcelain` for the dirty check.
fn guest_state(vm: &str, user: &str) -> anyhow::Result<Option<GuestState>> {
    let Some(out) = guest_script(vm, user, &guest_state_script())? else {
        return Ok(None);
    };
    Ok(Some(parse_guest_state(&out)))
}

/// The probe script (see [`guest_state`]). Pure, so the quoting is
/// unit-testable.
fn guest_state_script() -> String {
    format!(
        "git rev-parse --git-dir >/dev/null \
         && git config receive.denyCurrentBranch updateInstead \
         && {{ git rev-parse -q --verify HEAD >/dev/null || echo {UNBORN_MARKER}; }} \
         && git status --porcelain"
    )
}

/// Read the probe's output back: the marker line means HEAD is unborn, any
/// other non-empty line is a `git status --porcelain` entry. Pure.
fn parse_guest_state(out: &str) -> GuestState {
    let mut state = GuestState {
        dirty: false,
        unborn_head: false,
    };
    for line in out.lines() {
        if line == UNBORN_MARKER {
            state.unborn_head = true;
        } else if !line.is_empty() {
            state.dirty = true;
        }
    }
    state
}

/// Initialize the guest work dir as a git repo — over ssh, when the probe
/// reports the dir isn't one yet. The same setup the guest's boot-time
/// `minnixsoda-git-init` performs, minus the boot: the boot-time service is
/// a convenience, not a precondition of the first `soda git push`. The
/// trailing `git status --porcelain` reports the dir's dirtiness in the same
/// round trip — files that were lying around become untracked ones, which
/// the caller's dirty check refuses, by design. The fresh repo is unborn by
/// construction.
fn init_guest_repo(vm: &str, user: &str, branch: &str) -> anyhow::Result<GuestState> {
    let Some(out) = guest_script(vm, user, &init_script(branch))? else {
        anyhow::bail!(
            "the guest work dir ({}) is still not a git repo after initializing it",
            crate::sync::remote_dir()
        );
    };
    println!(
        "initialized the guest work dir {} as a git repo (branch '{branch}')",
        crate::sync::remote_dir()
    );
    Ok(GuestState {
        dirty: !out.trim().is_empty(),
        unborn_head: true,
    })
}

/// The init script (pure; unit-tested for its quoting): the branch is
/// spliced into a command line the guest's shell parses, so it goes through
/// [`sh_quote`].
fn init_script(branch: &str) -> String {
    format!(
        "git init -q -b {} && git config receive.denyCurrentBranch updateInstead \
         && git status --porcelain",
        sh_quote(branch)
    )
}

/// Point the guest's unborn HEAD at the branch being pushed. A repo with no
/// commits has HEAD on whatever branch name `git init` picked — git's
/// default, rarely the host's — and `receive.denyCurrentBranch =
/// updateInstead` checks out only pushes to the branch that is checked out:
/// without this, a first push would create `refs/heads/<branch>` and report
/// success while the guest's work tree stayed empty. HEAD is unborn, so
/// there is no checkout state to disturb.
fn point_guest_head_at(vm: &str, user: &str, branch: &str) -> anyhow::Result<()> {
    if guest_script(vm, user, &point_head_script(branch))?.is_none() {
        anyhow::bail!(
            "the guest work dir ({}) stopped being a git repo mid-push",
            crate::sync::remote_dir()
        );
    }
    Ok(())
}

/// The HEAD-pointing script (pure; unit-tested for its quoting, see
/// [`init_script`]).
fn point_head_script(branch: &str) -> String {
    format!(
        "git symbolic-ref HEAD {}",
        sh_quote(&format!("refs/heads/{branch}"))
    )
}

/// `soda git push <vm> [branch]`: sync a branch from the host into the guest
/// work dir (ADR-0023). The host's branch is pushed into the guest's
/// `refs/heads/<branch>`, checked out in place by the guest's
/// `receive.denyCurrentBranch = updateInstead`. When the guest has commits
/// the host branch doesn't, they are pulled into the host only after asking
/// (a pull rewrites the host's checked-out branch — never automatically);
/// `--force` skips the question and overwrites the guest's branch with the
/// host's instead. Refuses on uncommitted changes on either side.
pub fn git_push(args: &SyncCmdArgs) -> anyhow::Result<()> {
    let SyncCmdArgs {
        vm,
        user,
        branch,
        force,
    } = args;
    let branch = checked_branch(branch)?;
    let force = *force;

    // The host side of the sync is the user's own working tree (as with the
    // rsync sync): the checked-out branch must be the one being synced, and
    // only committed history may cross the boundary — uncommitted host
    // changes would otherwise land in the guest as if committed.
    let host_branch = current_branch()?.ok_or_else(|| {
        anyhow::anyhow!("host cwd is in detached HEAD state — check out a branch first")
    })?;
    if host_branch != branch {
        anyhow::bail!(
            "host is on branch '{host_branch}', not '{branch}' — \
             check out '{branch}' first (soda git push syncs the checked-out branch)"
        );
    }
    require_clean_host("git push")?;

    // Guest state first: refuse before transferring anything. A work dir
    // that isn't a repo yet is initialized right here rather than refused —
    // the VM is up (the probe just talked to it), so the sync can set the
    // repo up itself instead of sending the user off to reboot the VM.
    let state = match guest_state(vm, user)? {
        Some(state) => state,
        None => init_guest_repo(vm, user, &branch)?,
    };
    if state.dirty {
        anyhow::bail!(
            "the guest has uncommitted changes in {} — commit or stash them \
             inside the VM before pushing",
            crate::sync::remote_dir()
        );
    }

    ensure_remote(vm, user, force)?;

    // The guest's branch tip, learned without creating any local ref for it.
    let guest_tip = guest_branch_tip(vm, &branch)?;
    // Diverged histories. `--force` replaces the guest's branch with the
    // host's as-is: guest commits the host branch doesn't have are discarded
    // from it (the push refspec is forced, so the replacement is wholesale).
    // Otherwise those commits are pulled into the host asked-for, never
    // automatically — a pull rewrites the host's checked-out branch.
    if !guest_tip.is_empty() && guest_tip != local_head()? {
        let remote_ref = fetch_guest_branch(vm, &branch)?;
        // Commits the guest has that this host branch doesn't (0 when only
        // the host is ahead — then the push below just fast-forwards).
        let behind = rev_count(&format!("{branch}..{remote_ref}"))?;
        if behind > 0 {
            println!("the guest has {behind} commit(s) on '{branch}' this host branch doesn't");
            if force {
                println!("  overwriting them (--force)");
            } else if crate::confirm("pull them into the host first?").unwrap_or(false) {
                // `confirm` refuses a stdin that isn't a terminal; fold that
                // into the "no" — the error below is the answer for scripts too.
                integrate_guest_commits(&remote_ref)?;
            } else {
                anyhow::bail!(
                    "not pushing — run `soda git pull {vm} {branch}` to integrate \
                     the guest's commits first, or pass --force to overwrite \
                     the guest's branch with the host's"
                );
            }
        }
    }

    // A guest repo with no commits yet has its unborn HEAD on whatever
    // branch name `git init` picked — not necessarily this one — and
    // `updateInstead` checks out only the checked-out branch. Point HEAD at
    // the branch being pushed first, or the push below would create it and
    // report success while the guest's work tree stayed empty.
    if state.unborn_head {
        point_guest_head_at(vm, user, &branch)?;
    }

    // Push the branch into the guest's refs/heads/<branch>; the guest's
    // `updateInstead` checks it out in place and refuses if that would
    // clobber anything (it can't: the guest is clean, and its tip is an
    // ancestor of what we push — or `--force` said to replace it).
    let refspec = sync_push_refspec(&branch);
    println!(
        "git push: pushing '{branch}' -> {vm}:{}",
        crate::sync::remote_dir()
    );
    run_git(&["push", vm, &refspec])?;
    println!("in sync: {vm}'s checkout now matches host '{branch}'");
    Ok(())
}

/// `soda git pull <vm> [branch]`: sync a branch from the guest work dir into
/// the host cwd (ADR-0023). Fetches the guest's `refs/heads/<branch>`, checks
/// out a matching host branch when it doesn't exist yet, and fast-forwards
/// (or merges) it into the host's copy. Refuses on uncommitted host changes;
/// host commits ahead of the guest are kept by a merge, never discarded.
pub fn git_pull(args: &SyncCmdArgs) -> anyhow::Result<()> {
    let SyncCmdArgs {
        vm,
        user,
        branch,
        force,
    } = args;
    let branch = checked_branch(branch)?;
    let force = *force;

    require_host_repo()?;
    require_clean_host("git pull")?;
    // A guest work dir that isn't a repo yet has nothing to pull — say so,
    // instead of demanding a VM restart so the boot-time init runs. Only
    // commits that exist can cross the boundary; `git push` creates the
    // guest repo, a pull cannot.
    if guest_state(vm, user)?.is_none() {
        anyhow::bail!(
            "the guest work dir ({}) is not a git repo — there is nothing \
             to pull yet (soda git push initializes it)",
            crate::sync::remote_dir()
        );
    }
    ensure_remote(vm, user, force)?;

    // A guest with no such branch can't satisfy the fetch — a fresh,
    // commit-less guest is the normal first-use case — so refuse with the
    // state of the world instead of git's raw "couldn't find remote ref".
    if guest_branch_tip(vm, &branch)?.is_empty() {
        anyhow::bail!("the guest has no '{branch}' branch to pull — nothing to do");
    }

    let remote_ref = fetch_guest_branch(vm, &branch)?;
    println!("git pull: fetched '{branch}' from {vm}");

    // A matching host branch doesn't exist yet: check one out at the fetched
    // tip (the host tree is clean, so the switch is safe).
    if !local_branch_exists(&branch)? {
        run_git(&["checkout", "-q", "-B", &branch, &remote_ref])?;
        println!("created host branch '{branch}' from {vm}");
        return Ok(());
    }
    if current_branch()?.as_deref() != Some(branch.as_str()) {
        run_git(&["checkout", "-q", &branch])?;
    }

    let ahead = rev_count(&format!("{remote_ref}..{branch}"))?;
    if ahead == 0 {
        // The host branch is an ancestor of (or equal to) the guest's: a
        // plain fast-forward (or a no-op when already in sync).
        run_git(&["merge", "--ff-only", "--no-progress", &remote_ref])?;
        println!("in sync: host '{branch}' matches {vm}");
    } else {
        // The host has commits the guest doesn't: merge the guest's in
        // (keeping the host's) — the mirror image of what git push does.
        println!(
            "the host has {ahead} commit(s) '{vm}' doesn't — \
             merging {vm}'s '{branch}' in"
        );
        run_git(&["merge", "--no-edit", "--no-progress", &remote_ref])?;
    }
    Ok(())
}

/// Refuse a sync when the host working tree has uncommitted changes: only
/// committed history crosses the boundary (ADR-0023).
fn require_clean_host(cmd: &str) -> anyhow::Result<()> {
    let status = git_output(&["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        anyhow::bail!(
            "host has uncommitted changes — commit or stash them before \
             soda {cmd} (only committed history crosses the boundary)"
        );
    }
    Ok(())
}

/// Refuse a sync when the cwd isn't inside a git repository: the host side
/// of every sync is the cwd's checked-out work tree, and without one there
/// is nothing to sync. Without this probe, git's own "not a git repository"
/// refusal would leak out of an unrelated check and get misreported as a
/// detached HEAD (see [`current_branch`]).
fn require_host_repo() -> anyhow::Result<()> {
    let out = Command::new(git_bin())
        .args(["rev-parse", "--git-dir"])
        .output()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "the cwd is not inside a git repository — \
             soda git push/git pull sync the host repo's checked-out branch, \
             so run them from inside it"
        );
    }
    Ok(())
}

/// The guest's `refs/heads/<branch>` tip commit (empty string when the guest
/// has no such branch or no commits at all).
fn guest_branch_tip(vm: &str, branch: &str) -> anyhow::Result<String> {
    let out = git_output(&["ls-remote", vm, &format!("refs/heads/{branch}")])?;
    Ok(out
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string())
}

/// Fetch the guest's `refs/heads/<branch>` into
/// `refs/remotes/<vm>/<branch>` (a per-invocation refspec: no stored fetch
/// config, so a bare `git fetch <vm>` keeps behaving like the `host/*`
/// mirror). Returns the local ref name to merge/compare against.
fn fetch_guest_branch(vm: &str, branch: &str) -> anyhow::Result<String> {
    let remote_ref = format!("refs/remotes/{vm}/{branch}");
    run_git(&["fetch", vm, &format!("+refs/heads/{branch}:{remote_ref}")])?;
    Ok(remote_ref)
}

/// Fold the guest's commits, already fetched into `remote_ref` by the
/// caller, into the host's checked-out branch: merge when the histories
/// share a base (the normal case after the first sync), rebase when they
/// don't (the guest's branch was rebased or rewritten — a merge would
/// produce a history the guest's `updateInstead` then refuses to check
/// out). Conflicts surface git's own markers in the host working tree; the
/// caller tells the user to resolve and re-run.
fn integrate_guest_commits(remote_ref: &str) -> anyhow::Result<()> {
    // `--allow-unrelated-histories`: the host and guest repos start out as
    // two unrelated `git init`s (the guest's is created by
    // minnixsoda-git-init), so their first common merge needs the flag.
    let merge = Command::new(git_bin())
        .args([
            "merge",
            "--no-edit",
            "--no-progress",
            "--allow-unrelated-histories",
            remote_ref,
        ])
        .status()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if merge.success() {
        return Ok(());
    }
    // The merge didn't apply (conflict markers, or a history git refuses to
    // merge): rebase the host's commits onto the guest's instead, which
    // always yields a fast-forwardable result. Conflicts stop the rebase
    // mid-way with markers in the working tree — the caller's error tells
    // the user to resolve, `git rebase --continue`, and re-run.
    //
    // Undo the half-started merge first, but only when one is actually in
    // progress: a merge that failed before starting (index lock, unborn
    // branch, …) has nothing to abort, and `merge --abort`'s "no merge to
    // abort" error must not replace the failure that got us here.
    if git_output(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok() {
        run_git(&["merge", "--abort"])?;
    }
    println!("  the merge didn't apply cleanly — rebasing the host's commits instead");
    let rebase = Command::new(git_bin())
        .args(["rebase", "--no-progress", remote_ref])
        .status()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if !rebase.success() {
        anyhow::bail!(
            "rebasing the host's commits onto the guest's failed — resolve the \
             conflicts in the host working tree, `git rebase --continue`, \
             then re-run soda git push"
        );
    }
    Ok(())
}

/// `git rev-list --count <range>` as a number.
fn rev_count(range: &str) -> anyhow::Result<u32> {
    let out = git_output(&["rev-list", "--count", range])?;
    Ok(out.trim().parse().unwrap_or(0))
}

/// Whether a local branch exists (`git show-ref --verify --quiet`).
fn local_branch_exists(branch: &str) -> anyhow::Result<bool> {
    let ok = Command::new(git_bin())
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .status()
        .map(|s| s.success())
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    Ok(ok)
}

/// The cwd's current branch, or `None` on a detached HEAD. Bails with a
/// distinct error when the cwd isn't inside a git repository at all —
/// callers report `None` as "detached HEAD", which would be misleading
/// without a repo (see [`require_host_repo`]).
pub fn current_branch() -> anyhow::Result<Option<String>> {
    let out = Command::new(git_bin())
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if !out.status.success() {
        // symbolic-ref refuses both a detached HEAD and a cwd outside any
        // repo; tell the two apart before reporting a detached HEAD.
        require_host_repo()?;
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// The cwd's HEAD commit (`rev-parse HEAD`).
fn local_head() -> anyhow::Result<String> {
    Ok(git_output(&["rev-parse", "HEAD"])?.trim().to_string())
}

/// Validate a branch name against git's ref rules before it reaches a
/// remote (pure; the sync commands' one input the user types).
pub fn checked_branch(branch: &str) -> anyhow::Result<String> {
    validate_branch(branch).map_err(anyhow::Error::msg)?;
    Ok(branch.to_string())
}

/// Where bare host pushes (no explicit refspec) land in the guest repo: the
/// host's branches become `host/<branch>` remote-tracking refs there, never
/// the guest's own `refs/heads/*`. The `soda git push`/`soda git pull`
/// commands (ADR-0023) push/pull the branch into `refs/heads/*` explicitly;
/// this refspec only governs what a plain, unwrapped `git push <vm>` does.
/// Forced (`+`), like a fetch refspec: `host/*` only mirrors the host and
/// never holds guest work, so a rebased host branch just replaces it.
const HOST_PUSH_REFSPEC: &str = "+refs/heads/*:refs/remotes/host/*";

/// Pin `remote.<vm>.push` to [`HOST_PUSH_REFSPEC`]. git consults it both for a
/// bare `git push <vm>` and to map the `<dst>` of `git push <vm> <branch>`, so
/// both forms land in `host/*`. `--replace-all` keeps re-runs idempotent and
/// upgrades remotes configured before this refspec existed (re-running
/// `git-remote` on them hits the NoOp branch, then lands here).
fn set_host_push_refspec(vm: &str) -> anyhow::Result<()> {
    let key = format!("remote.{vm}.push");
    run_git(&[
        "config",
        "--local",
        "--replace-all",
        &key,
        HOST_PUSH_REFSPEC,
    ])
}

/// git refuses the `ext` transport by default (it can run an arbitrary
/// command, so git treats it like `fd`: opt-in only) — without this, every
/// unwrapped `git push <vm>` / `git pull <vm>` ADR-0013 promises would fail
/// with "transport 'ext' not allowed". `git-remote` is the one place minnixsoda
/// creates such a remote, so it's the right place to opt the repo in, scoped
/// to local config rather than the user's global git config.
fn allow_ext_protocol() -> anyhow::Result<()> {
    run_git(&["config", "--local", "protocol.ext.allow", "always"])
}

/// What `git_remote` should do, given the remote's current URL (`None` if it
/// doesn't exist yet). Pure; unit-tested without touching git (mirrors
/// `sync.rs::plan_pull`'s injected-decision test style).
fn plan_remote_write(existing: Option<&str>, desired: &str, force: bool) -> RemoteAction {
    match existing {
        None => RemoteAction::Add,
        Some(u) if u == desired => RemoteAction::NoOp,
        Some(_) if force => RemoteAction::Overwrite,
        Some(u) => RemoteAction::Refuse(u.to_string()),
    }
}

enum RemoteAction {
    Add,
    Overwrite,
    NoOp,
    Refuse(String),
}

/// `git remote get-url <vm>` in the cwd; a non-zero exit (no such remote) is
/// `None` rather than an error.
fn current_remote_url(vm: &str) -> anyhow::Result<Option<String>> {
    let out = Command::new(git_bin())
        .args(["remote", "get-url", vm])
        .output()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// Run git inheriting stdio — the interactive steps (merge conflict markers,
/// push progress, and git's own refusals) go straight to the terminal.
fn run_git(args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new(git_bin())
        .args(args)
        .status()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if !status.success() {
        anyhow::bail!("git {} failed ({status})", args.join(" "));
    }
    Ok(())
}

/// Run `git` capturing stdout, inheriting stderr (so git's progress and
/// refusals still reach the terminal). The error carries git's stderr.
fn git_output(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new(git_bin())
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("running git: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep() -> SshEndpoint {
        SshEndpoint {
            host: "127.0.0.1".into(),
            port: 2233,
        }
    }

    fn as_strings(argv: &[OsString]) -> Vec<String> {
        argv.iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn proxy_argv_targets_endpoint_with_hardened_opts_and_service() {
        let argv = as_strings(&build_proxy_argv("web", &ep(), "root", "git-upload-pack"));
        assert!(argv.windows(2).any(|w| w == ["-p", "2233"]));
        assert!(argv.contains(&"root@127.0.0.1".to_string()));
        assert!(argv.iter().any(|a| a == "IdentitiesOnly=yes"));
        // Trailing two elements are exactly the service then the work dir.
        assert_eq!(
            &argv[argv.len() - 2..],
            ["git-upload-pack", "/var/work/project"]
        );
    }

    #[test]
    fn guest_cmd_argv_creates_enters_and_runs_in_the_work_dir() {
        let argv = as_strings(&build_guest_cmd_argv(
            "web",
            &ep(),
            "root",
            "git status --porcelain",
        ));
        assert!(argv.windows(2).any(|w| w == ["-p", "2233"]));
        assert!(argv.contains(&"root@127.0.0.1".to_string()));
        // The remote command creates the work dir, enters it, then runs the
        // script — all path/branch words quoted for the guest's shell.
        assert!(argv
            .last()
            .unwrap()
            .starts_with("mkdir -p '/var/work/project' && cd '/var/work/project' && "));
        // Hardened identity options are in there, as everywhere.
        assert!(argv.iter().any(|a| a == "IdentitiesOnly=yes"));
    }

    #[test]
    fn sh_quote_makes_shell_metacharacters_inert() {
        assert_eq!(sh_quote("main"), "'main'");
        assert_eq!(sh_quote("/var/work/project"), "'/var/work/project'");
        // git allows these in ref names; the quotes keep the guest's shell
        // from executing or expanding them.
        assert_eq!(sh_quote("wonky';touch x"), "'wonky'\\'';touch x'");
        assert_eq!(sh_quote("a$b`c"), "'a$b`c'");
    }

    #[test]
    fn guest_state_script_survives_an_unborn_head() {
        let script = guest_state_script();
        // The repo probe must work on the empty repo a fresh `git init`
        // leaves (where `rev-parse HEAD` dies with "ambiguous argument"):
        assert!(script.contains("rev-parse --git-dir"));
        // The push-safety the boot-time init re-asserts, kept intact here
        // against an rsync-copied `.git/config`:
        assert!(script.contains("receive.denyCurrentBranch updateInstead"));
        // An unresolved HEAD is reported as the marker, not an error:
        assert!(script.contains(&format!("echo {UNBORN_MARKER}")));
        assert!(script.contains("git status --porcelain"));
    }

    #[test]
    fn parse_guest_state_distinguishes_dirty_unborn_and_clean() {
        let clean = parse_guest_state("");
        assert!(!clean.dirty && !clean.unborn_head);
        let unborn = parse_guest_state("@unborn\n");
        assert!(!unborn.dirty && unborn.unborn_head);
        let dirty = parse_guest_state("?? scratch.txt\n");
        assert!(dirty.dirty && !dirty.unborn_head);
        let both = parse_guest_state("@unborn\nM a.txt\n");
        assert!(both.dirty && both.unborn_head);
    }

    #[test]
    fn init_and_head_scripts_quote_the_branch() {
        // A branch name git accepts but a shell would execute must arrive
        // quoted (see sh_quote_makes_shell_metacharacters_inert).
        let weird = "wonky';touch${IFS}pwned";
        assert!(init_script(weird).contains(&format!("git init -q -b {}", sh_quote(weird))));
        assert!(init_script(weird).contains("receive.denyCurrentBranch updateInstead"));
        assert!(init_script("main").ends_with("git status --porcelain"));
        assert_eq!(
            point_head_script(weird),
            format!(
                "git symbolic-ref HEAD {}",
                sh_quote(&format!("refs/heads/{weird}"))
            )
        );
    }

    #[test]
    fn allowed_services_covers_upload_and_receive_pack_only() {
        assert!(ALLOWED_SERVICES.contains(&"git-upload-pack"));
        assert!(ALLOWED_SERVICES.contains(&"git-receive-pack"));
        assert!(!ALLOWED_SERVICES.contains(&"anything-else"));
    }

    #[test]
    fn host_push_refspec_targets_remote_tracking_refs_not_guest_branches() {
        let (src, dst) = HOST_PUSH_REFSPEC.split_once(':').unwrap();
        assert_eq!(src, "+refs/heads/*");
        assert_eq!(dst, "refs/remotes/host/*");
    }

    #[test]
    fn plan_remote_write_covers_all_branches() {
        let desired = "ext::soda git-proxy web --user root";
        assert!(matches!(
            plan_remote_write(None, desired, false),
            RemoteAction::Add
        ));
        assert!(matches!(
            plan_remote_write(Some(desired), desired, false),
            RemoteAction::NoOp
        ));
        assert!(matches!(
            plan_remote_write(Some("other-url"), desired, true),
            RemoteAction::Overwrite
        ));
        assert!(matches!(
            plan_remote_write(Some("other-url"), desired, false),
            RemoteAction::Refuse(u) if u == "other-url"
        ));
    }

    #[test]
    fn checked_branch_accepts_ordinary_names_and_rejects_odd_ones() {
        assert_eq!(checked_branch("main").unwrap(), "main");
        assert_eq!(checked_branch("feat/a-b").unwrap(), "feat/a-b");
        assert!(checked_branch("-x").is_err()); // argv injection
        assert!(checked_branch("a..b").is_err());
        assert!(checked_branch("").is_err());
    }
}
