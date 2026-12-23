//! End-to-end tests for `soda git push` / `soda git pull` (ADR-0023).
//!
//! The "guest" is a local directory standing in for the VM's work dir, and
//! the "VM" is a fake `ssh` (via `$MINNIXSODA_SSH`) that executes the remote
//! command in that directory with `sh -c` — so both sides are real git repos
//! and the whole flow (guards, fetch, merge, push with `updateInstead`,
//! checkout) is exercised without a VM. The env-var overrides
//! (`MINNIXSODA_GIT`, `MINNIXSODA_SSH`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`)
//! are the same hooks the unit tests in the crates use.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One test scenario: a host repo, a guest repo, and the env that points the
/// CLI at them.
struct Fixture {
    dir: PathBuf,
    host: PathBuf,
    guest: PathBuf,
    /// The fake `ssh` executable that runs remote commands in `guest`.
    ssh: PathBuf,
    /// The fixture's `$HOME` (the guest repo's `safe.directory` lives there).
    home: PathBuf,
}

/// The shape of the fixture's guest work dir.
enum GuestRepo {
    /// A clone of the host's first commit — the already-synced case a real
    /// first `soda git push` leaves behind (not an unrelated `git init` of
    /// the guest's own, which counts as guest commits the host doesn't
    /// have and so makes a push ask).
    Committed,
    /// A fresh `git init` with no commits — exactly what the guest's
    /// boot-time `minnixsoda-git-init` leaves behind on a new VM: an unborn
    /// HEAD on git's default branch name, `updateInstead` set.
    Empty,
    /// No repo at all — a work dir the boot-time init never touched.
    Missing,
}

impl Fixture {
    fn new(tag: &str, repo: GuestRepo) -> Fixture {
        let dir = std::env::temp_dir().join(format!("minnixsoda-gitsync-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let host = dir.join("host");
        let guest = dir.join("guest");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::create_dir_all(&guest).unwrap();

        // The host repo starts with one commit on `main` (a clean tree is a
        // precondition of every sync) — first, so the committed guest can
        // be a clone of it.
        git(&host, &["init", "-q", "-b", "main"]);
        git(&host, &["config", "user.email", "host@test"]);
        git(&host, &["config", "user.name", "Host"]);
        std::fs::write(host.join("a.txt"), "host a\n").unwrap();
        git(&host, &["add", "."]);
        git(&host, &["commit", "-qm", "host a"]);

        // The guest repo mirrors the VM's work dir in the shape the test
        // needs (see [`GuestRepo`]).
        match repo {
            GuestRepo::Committed => {
                git(
                    &dir,
                    &[
                        "clone",
                        "-q",
                        &host.to_string_lossy(),
                        &guest.to_string_lossy(),
                    ],
                );
                git(&guest, &["config", "user.email", "guest@test"]);
                git(&guest, &["config", "user.name", "Guest"]);
                git(
                    &guest,
                    &["config", "receive.denyCurrentBranch", "updateInstead"],
                );
            }
            GuestRepo::Empty => {
                // No `-b`, like the real boot-time init: the unborn HEAD
                // lands on git's default branch name, not the host's.
                git(&guest, &["init", "-q"]);
                git(
                    &guest,
                    &["config", "receive.denyCurrentBranch", "updateInstead"],
                );
            }
            GuestRepo::Missing => {}
        }

        let ssh = write_fake_ssh(&guest);
        let home = dir.join("home");
        Fixture {
            dir,
            host,
            guest,
            ssh,
            home,
        }
    }

    /// The env the CLI commands run under: git/ssh overrides + isolated data
    /// and runtime dirs (the tool key and the ssh endpoint live there).
    fn env(&self) -> Vec<(String, String)> {
        let env = vec![
            (
                "MINNIXSODA_GIT".into(),
                git_bin().to_string_lossy().into_owned(),
            ),
            (
                "MINNIXSODA_SSH".into(),
                self.ssh.to_string_lossy().into_owned(),
            ),
            (
                "XDG_DATA_HOME".into(),
                self.dir.join("data").to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                self.dir.join("run").to_string_lossy().into_owned(),
            ),
            ("HOME".into(), self.home.to_string_lossy().into_owned()),
            // The guest work dir override (see sync.rs) — the fixture's guest
            // repo stands in for /var/work/project.
            (
                "MINNIXSODA_GUEST_DIR".into(),
                self.guest.to_string_lossy().into_owned(),
            ),
        ];
        for d in ["data", "run"] {
            std::fs::create_dir_all(self.dir.join(d)).unwrap();
        }
        std::fs::create_dir_all(&self.home).unwrap();
        // The real guest gets this from minnixsoda-git-init (nix/guest/base.nix);
        // without it git refuses to touch a repo owned by another uid. It has
        // to happen here, with HOME already pointing at the fixture's home.
        let _ = std::process::Command::new(git_bin())
            .args([
                "config",
                "--global",
                "--add",
                "safe.directory",
                &self.guest.to_string_lossy(),
            ])
            .env("HOME", &self.home)
            .status();
        // The tool key must exist (the commands check for it).
        std::fs::create_dir_all(self.dir.join("data").join("minnixsoda")).unwrap();
        std::fs::write(
            self.dir
                .join("data")
                .join("minnixsoda")
                .join("minnixsoda_ed25519"),
            "fake key\n",
        )
        .unwrap();
        // The VM's published endpoint (the fake ssh ignores host/port anyway).
        std::fs::create_dir_all(self.dir.join("run").join("minnixsoda").join("vm")).unwrap();
        std::fs::write(
            self.dir
                .join("run")
                .join("minnixsoda")
                .join("vm")
                .join("ssh.endpoint"),
            "127.0.0.1:2222\n",
        )
        .unwrap();
        env
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git_bin() -> PathBuf {
    std::env::var_os("MINNIXSODA_GIT")
        .map(PathBuf::from)
        .unwrap_or_else(|| "git".into())
}

/// Write a fake `ssh` that runs the remote command. The real command line
/// is `<opts...> -p <port> user@host '<remote command>'`; the script skips
/// every option (and its value), then the single `[user@]host` destination,
/// and runs the rest — like the real ssh, which lands in the login home
/// dir and does no `cd` of its own: the remote commands carry their work
/// dir (creating it if missing), and the git services take it as an
/// argument. The destination is shifted off by position, not by an
/// `*@*` pattern — the remote command is allowed to contain `@` (the
/// guest-state probe's `@unborn` marker does).
fn write_fake_ssh(guest_dir: &Path) -> PathBuf {
    let path = guest_dir.parent().unwrap().join("fake-ssh.sh");
    let script = r#"#!/bin/sh
# fake ssh: skip options (and the value of -p/-o/-i/-F), then the one
# user@host destination; the rest is the remote command.
while [ $# -gt 0 ]; do
  case "$1" in
    -p|-o|-i|-F) shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
[ $# -gt 0 ] && shift
exec sh -c "$*"
"#;
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(git_bin())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The PATH for the CLI under test: the `ext::` remote URL runs
/// `soda git-proxy` from PATH (git-remote-ext does not know where this test
/// binary lives).
fn test_path() -> String {
    format!(
        "{}:{}",
        std::env::var("PATH").unwrap_or_default(),
        std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .display()
    )
}

/// Run `soda` under the fixture env, from the host repo.
fn soda(fx: &Fixture, args: &[&str]) -> std::process::Output {
    soda_from(fx, &fx.host, args)
}

/// Run `soda` with the fixture env, from `cwd` —
/// `soda` runs it from the host repo, this from anywhere.
fn soda_from(fx: &Fixture, cwd: &Path, args: &[&str]) -> std::process::Output {
    let exe = env!("CARGO_BIN_EXE_soda");
    let mut cmd = Command::new(exe);
    cmd.args(args);
    cmd.current_dir(cwd);
    cmd.env("PATH", test_path());
    for (k, v) in fx.env() {
        cmd.env(k, v);
    }
    cmd.output().expect("run soda")
}

/// Run `soda` from the host repo with a terminal on stdin — the only way
/// to answer the `confirm` prompts, which refuse a stdin that isn't one —
/// feeding `input` to it through `script` (util-linux). `None` where
/// `script` isn't available (the caller skips; the non-interactive refusal
/// is covered by the plain `soda` tests).
fn soda_tty(fx: &Fixture, args: &[&str], input: &str) -> Option<std::process::Output> {
    let have_script = Command::new("script")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if !have_script {
        eprintln!("skipping: script(1) is not available here");
        return None;
    }
    let exe = env!("CARGO_BIN_EXE_soda");
    let mut cmd = Command::new("script");
    // -e: exit with the child's code; the exe is quoted for the shell -c
    // string (test-binary paths contain no quotes).
    cmd.args([
        "-qec",
        &format!("'{}' {}", exe, args.join(" ")),
        "/dev/null",
    ]);
    cmd.current_dir(&fx.host);
    cmd.env("PATH", test_path());
    for (k, v) in fx.env() {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn script");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    Some(child.wait_with_output().expect("wait for script"))
}

fn assert_ok(out: &std::process::Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed:\n{}\n--- stderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_err(out: &std::process::Output, what: &str, needle: &str) {
    assert!(
        !out.status.success(),
        "{what} should have failed, got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(needle),
        "{what} error should mention {needle:?}:\n{stderr}"
    );
}

/// A fresh fixture with the usual committed guest repo.
fn fixture(tag: &str) -> Fixture {
    Fixture::new(tag, GuestRepo::Committed)
}

#[test]
fn push_syncs_a_clean_branch_and_is_idempotent() {
    let fx = fixture("push-clean");
    // No remote configured yet: git push configures it itself.
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_ok(&out, "git push");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("in sync"),
        "expected a sync confirmation, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // The guest checkout now matches the host's.
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("a.txt")).unwrap(),
        "host a\n"
    );
    assert_eq!(
        git(&fx.guest, &["rev-parse", "HEAD"]).trim(),
        git(&fx.host, &["rev-parse", "HEAD"]).trim()
    );

    // Running it again re-syncs without error (idempotent).
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_ok(&out, "git push (second run)");
}

#[test]
fn push_refuses_a_dirty_guest() {
    let fx = fixture("push-dirty-guest");
    std::fs::write(fx.guest.join("scratch.txt"), "in progress\n").unwrap();
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_err(&out, "git push", "uncommitted changes");
}

#[test]
fn push_refuses_a_dirty_host() {
    let fx = fixture("push-dirty-host");
    std::fs::write(fx.host.join("b.txt"), "wip\n").unwrap();
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_err(&out, "git push", "uncommitted changes");
}

#[test]
fn push_refuses_a_branch_mismatch() {
    let fx = fixture("push-branch-mismatch");
    // Ask for a branch that isn't the checked-out one: the sync commands
    // only ever sync what the host has checked out.
    git(&fx.host, &["checkout", "-qb", "other"]);
    let out = soda(&fx, &["git", "push", "vm", "main"]);
    assert_err(&out, "git push", "not 'main'");
}

/// Diverge both sides the same way: the guest commits "guest b", the host
/// commits "host c", on top of a synced fixture.
fn diverge(fx: &Fixture) {
    std::fs::write(fx.guest.join("b.txt"), "guest b\n").unwrap();
    git(&fx.guest, &["add", "."]);
    git(&fx.guest, &["commit", "-qm", "guest b"]);

    std::fs::write(fx.host.join("c.txt"), "host c\n").unwrap();
    git(&fx.host, &["add", "."]);
    git(&fx.host, &["commit", "-qm", "host c"]);
}

#[test]
fn push_asks_before_integrating_guest_commits() {
    // The reported surprise: a push that silently merged the guest's commits
    // into the host. Now it asks first — and without a terminal to answer
    // on, it refuses, moving nothing on either side.
    let fx = fixture("push-ask");
    assert_ok(&soda(&fx, &["git", "push", "vm"]), "initial push");
    diverge(&fx);

    let out = soda(&fx, &["git", "push", "vm"]);
    assert_err(&out, "git push", "soda git pull");
    // Nothing moved: the host wasn't merged into, the guest wasn't pushed to.
    let host_log = git(&fx.host, &["log", "--format=%s", "--no-decorate"]);
    assert!(!host_log.contains("guest b"), "host log:\n{host_log}");
    let guest_log = git(&fx.guest, &["log", "--format=%s", "--no-decorate"]);
    assert!(!guest_log.contains("host c"), "guest log:\n{guest_log}");
}

#[test]
fn push_integrates_guest_commits_when_answered_yes() {
    // Answered "y", the guest's commits are folded into the host and both
    // sides end up with everything — the old automatic behavior, now asked
    // for.
    let fx = fixture("push-ask-yes");
    assert_ok(&soda(&fx, &["git", "push", "vm"]), "initial push");
    diverge(&fx);

    let Some(out) = soda_tty(&fx, &["git", "push", "vm"], "y\n") else {
        return;
    };
    assert_ok(&out, "git push (answered y)");

    let host_log = git(&fx.host, &["log", "--format=%s", "--no-decorate"]);
    assert!(host_log.contains("guest b"), "host log:\n{host_log}");
    assert!(host_log.contains("host c"), "host log:\n{host_log}");
    let guest_log = git(&fx.guest, &["log", "--format=%s", "--no-decorate"]);
    assert!(guest_log.contains("host c"), "guest log:\n{guest_log}");
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("c.txt")).unwrap(),
        "host c\n"
    );
}

#[test]
fn push_force_overwrites_the_guests_newer_commits() {
    // `--force` replaces the guest's branch with the host's as-is: the
    // guest's commits the host doesn't have are discarded from it, nothing
    // is pulled into the host, and no terminal is needed — force skips the
    // question entirely.
    let fx = fixture("push-force");
    assert_ok(&soda(&fx, &["git", "push", "vm"]), "initial push");
    diverge(&fx);

    let out = soda(&fx, &["git", "push", "--force", "vm"]);
    assert_ok(&out, "git push --force");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("overwriting them (--force)"),
        "expected an overwrite note, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // The guest's branch is the host's, wholesale: same tip, same tree,
    // its own commit gone from the branch and its file from the work tree.
    assert_eq!(
        git(&fx.guest, &["rev-parse", "HEAD"]).trim(),
        git(&fx.host, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("c.txt")).unwrap(),
        "host c\n"
    );
    assert!(!fx.guest.join("b.txt").exists());
    let guest_log = git(&fx.guest, &["log", "--format=%s", "--no-decorate"]);
    assert!(!guest_log.contains("guest b"), "guest log:\n{guest_log}");
    // And the host was never pulled into.
    let host_log = git(&fx.host, &["log", "--format=%s", "--no-decorate"]);
    assert!(!host_log.contains("guest b"), "host log:\n{host_log}");
}

#[test]
fn pull_creates_the_matching_host_branch() {
    let fx = fixture("pull-create");
    // The guest has a branch with commits the host doesn't have.
    git(&fx.guest, &["checkout", "-qb", "feature"]);
    std::fs::write(fx.guest.join("g.txt"), "guest g\n").unwrap();
    git(&fx.guest, &["add", "."]);
    git(&fx.guest, &["commit", "-qm", "guest g"]);

    let out = soda(&fx, &["git", "pull", "vm", "feature"]);
    assert_ok(&out, "git pull");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("created host branch"),
        "got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        git(&fx.host, &["rev-parse", "HEAD"]).trim(),
        git(&fx.guest, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(
        std::fs::read_to_string(fx.host.join("g.txt")).unwrap(),
        "guest g\n"
    );
}

#[test]
fn pull_fast_forwards_the_host_branch() {
    let fx = fixture("pull-ff");
    // Establish the shared base on both sides.
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_ok(&out, "initial push");
    std::fs::write(fx.guest.join("g.txt"), "guest g\n").unwrap();
    git(&fx.guest, &["add", "."]);
    git(&fx.guest, &["commit", "-qm", "guest g"]);

    let out = soda(&fx, &["git", "pull", "vm"]);
    assert_ok(&out, "git pull");
    assert_eq!(
        git(&fx.host, &["rev-parse", "HEAD"]).trim(),
        git(&fx.guest, &["rev-parse", "HEAD"]).trim()
    );
    assert_eq!(
        std::fs::read_to_string(fx.host.join("g.txt")).unwrap(),
        "guest g\n"
    );
}

#[test]
fn pull_refuses_a_dirty_host() {
    let fx = fixture("pull-dirty");
    std::fs::write(fx.host.join("wip.txt"), "wip\n").unwrap();
    let out = soda(&fx, &["git", "pull", "vm"]);
    assert_err(&out, "git pull", "uncommitted changes");
}

#[test]
fn sync_refuses_a_cwd_outside_any_git_repo() {
    let fx = fixture("not-a-repo");
    // A directory that is inside no git repo at all (the fixture's host and
    // guest repos live in sibling directories).
    let elsewhere = fx.dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    // No branch argument: the default-branch lookup must not misreport the
    // missing repo as a detached HEAD.
    let out = soda_from(&fx, &elsewhere, &["git", "push", "vm"]);
    assert_err(
        &out,
        "git push (outside a repo)",
        "not inside a git repository",
    );
    // An explicit branch gets past that lookup; the command itself must
    // still refuse with the same clear error, not a raw git one.
    let out = soda_from(&fx, &elsewhere, &["git", "pull", "vm", "main"]);
    assert_err(
        &out,
        "git pull (outside a repo)",
        "not inside a git repository",
    );
}

#[test]
fn push_rebases_when_the_guest_branch_was_rewritten() {
    let fx = fixture("push-rebase");
    // Establish a shared base.
    assert_ok(&soda(&fx, &["git", "push", "vm"]), "initial push");

    // The guest rewrites its branch history (a rebase in spirit): the
    // host's branch and the guest's no longer share a tip, and a merge
    // would produce a history the guest's updateInstead refuses to check
    // out. Simulated by rebuilding `main` from an orphan root.
    let guest_work = fx.guest.to_str().unwrap().to_string();
    let guest_git = format!("{guest_work}/.git");
    let rebuild = |args: &[&str]| -> std::process::Output {
        Command::new(git_bin())
            .args(args)
            .current_dir(&fx.guest)
            .env("GIT_DIR", &guest_git)
            .env("GIT_WORK_TREE", &guest_work)
            .output()
            .expect("run git (rebuild)")
    };
    let ok = rebuild(&["checkout", "--orphan", "tmp"]);
    assert!(
        ok.status.success(),
        "orphan checkout: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok = rebuild(&["rm", "-rfq", "."]);
    assert!(
        ok.status.success(),
        "rm: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    std::fs::write(fx.guest.join("g.txt"), "guest g\n").unwrap();
    let ok = rebuild(&["add", "g.txt"]);
    assert!(
        ok.status.success(),
        "add: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok = rebuild(&["commit", "-qm", "guest g (rewritten)"]);
    assert!(
        ok.status.success(),
        "commit: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    git(&fx.guest, &["branch", "-D", "main"]);
    git(&fx.guest, &["branch", "-m", "tmp", "main"]);

    // The host commits different work on top of the old base.
    std::fs::write(fx.host.join("h.txt"), "host h\n").unwrap();
    git(&fx.host, &["add", "."]);
    git(&fx.host, &["commit", "-qm", "host h"]);

    // The push asks before integrating the rewritten history (its commits
    // are ones this host branch doesn't have); answered "y", the
    // integration runs.
    let Some(out) = soda_tty(&fx, &["git", "push", "vm"], "y\n") else {
        return;
    };
    assert_ok(&out, "git push after guest rewrite");
    // Everything ended up on both sides, in step.
    let guest_log = git(&fx.guest, &["log", "--format=%s", "--no-decorate"]);
    assert!(guest_log.contains("host h"), "guest log:\n{guest_log}");
    assert!(
        guest_log.contains("guest g (rewritten)"),
        "guest log:\n{guest_log}"
    );
    assert_eq!(
        git(&fx.host, &["rev-parse", "HEAD"]).trim(),
        git(&fx.guest, &["rev-parse", "HEAD"]).trim()
    );
}

#[test]
fn sync_round_trip_keeps_both_sides_in_step() {
    // push → guest commits → pull → push: the full lifecycle from the issue.
    let fx = fixture("round-trip");
    assert_ok(&soda(&fx, &["git", "push", "vm"]), "push 1");

    std::fs::write(fx.guest.join("agent.txt"), "from the guest agent\n").unwrap();
    git(&fx.guest, &["add", "."]);
    git(&fx.guest, &["commit", "-qm", "agent work"]);

    assert_ok(&soda(&fx, &["git", "pull", "vm"]), "pull");
    assert_eq!(
        std::fs::read_to_string(fx.host.join("agent.txt")).unwrap(),
        "from the guest agent\n"
    );

    // Host commits on top, pushes again; the guest follows.
    std::fs::write(fx.host.join("h.txt"), "host h\n").unwrap();
    git(&fx.host, &["add", "."]);
    git(&fx.host, &["commit", "-qm", "host h"]);
    assert_ok(&soda(&fx, &["git", "push", "vm"]), "push 2");
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("h.txt")).unwrap(),
        "host h\n"
    );
    assert_eq!(
        git(&fx.host, &["rev-parse", "HEAD"]).trim(),
        git(&fx.guest, &["rev-parse", "HEAD"]).trim()
    );
}

#[test]
fn push_initializes_a_guest_work_dir_that_is_not_a_repo() {
    // The reported bad flow: a guest whose boot-time minnixsoda-git-init
    // hasn't run must not require a VM restart before the first git push —
    // the push sets the work dir up itself.
    let fx = Fixture::new("push-init", GuestRepo::Missing);
    // The dir may not even exist yet (no boot-time mkdir either).
    std::fs::remove_dir_all(&fx.guest).unwrap();
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_ok(&out, "git push");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("initialized the guest work dir"),
        "expected an init note, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    // The guest ends up holding the host's branch, checked out, files and all.
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("a.txt")).unwrap(),
        "host a\n"
    );
    assert_eq!(
        git(&fx.guest, &["rev-parse", "HEAD"]).trim(),
        git(&fx.host, &["rev-parse", "HEAD"]).trim()
    );
    // A second run is a plain re-sync, not another init.
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_ok(&out, "git push (second run)");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("initialized"),
        "second run should not re-initialize, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn push_into_an_empty_guest_repo_checks_the_branch_out() {
    // The reported crash: right after the VM's first boot the work dir is a
    // fresh `git init` with no commits. The state probe used to die on that
    // ("ambiguous argument 'HEAD'") — and even past it, the guest's unborn
    // HEAD sits on git's default branch name, not the pushed one, so
    // `updateInstead` would check nothing out. The push must survive the
    // empty repo and actually land the branch in the work tree.
    let fx = Fixture::new("push-empty", GuestRepo::Empty);
    git(&fx.host, &["checkout", "-qb", "git_sync"]);
    let out = soda(&fx, &["git", "push", "vm", "git_sync"]);
    assert_ok(&out, "git push");
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("a.txt")).unwrap(),
        "host a\n"
    );
    assert_eq!(
        git(&fx.guest, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/git_sync"
    );
    assert_eq!(
        git(&fx.guest, &["rev-parse", "HEAD"]).trim(),
        git(&fx.host, &["rev-parse", "HEAD"]).trim()
    );
}

#[test]
fn push_refuses_files_left_in_a_guest_dir_that_was_not_a_repo() {
    // Files that were just files become untracked ones once the dir is
    // initialized; the dirty-guest guard still refuses them instead of
    // checking the host's tree out around (or over) them.
    let fx = Fixture::new("push-init-dirty", GuestRepo::Missing);
    std::fs::write(fx.guest.join("scratch.txt"), "leftover\n").unwrap();
    let out = soda(&fx, &["git", "push", "vm"]);
    assert_err(&out, "git push", "uncommitted changes");
}

#[test]
fn pull_refuses_a_guest_with_nothing_to_pull() {
    // A work dir that isn't a repo yet has nothing to pull, and the message
    // says so instead of demanding a VM restart so the boot-time init runs.
    let fx = Fixture::new("pull-missing", GuestRepo::Missing);
    let out = soda(&fx, &["git", "pull", "vm"]);
    assert_err(&out, "git pull", "not a git repo");
    // A fresh empty repo (the first-boot state) has no branches either.
    let fx = Fixture::new("pull-empty", GuestRepo::Empty);
    let out = soda(&fx, &["git", "pull", "vm"]);
    assert_err(&out, "git pull", "no 'main' branch to pull");
}

#[test]
fn push_survives_shell_metacharacters_in_branch_names() {
    // git allows ; ' $ { } … in ref names, and the branch is spliced into
    // command lines the guest's shell parses (init, HEAD-pointing). Quoted,
    // the name reaches git intact; unquoted, the guest would execute it —
    // `pwned` would appear in the work dir.
    let fx = Fixture::new("push-hostile-branch", GuestRepo::Missing);
    let weird = "wonky';touch${IFS}pwned";
    git(&fx.host, &["checkout", "-qb", weird]);
    let out = soda(&fx, &["git", "push", "vm", weird]);
    assert_ok(&out, "git push");
    assert!(
        !fx.guest.join("pwned").exists(),
        "the branch name ran as shell code in the guest"
    );
    assert_eq!(
        git(&fx.guest, &["symbolic-ref", "HEAD"]).trim(),
        format!("refs/heads/{weird}")
    );
    assert_eq!(
        std::fs::read_to_string(fx.guest.join("a.txt")).unwrap(),
        "host a\n"
    );
}
