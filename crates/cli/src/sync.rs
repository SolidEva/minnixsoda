//! `soda sync-vm` / `soda sync-host` (ADR-0011).
//!
//! File sync is `rsync` over the *same* hardened SSH transport as `soda ssh`
//! ([`minnixsoda_common::ssh::ssh_rsh_command`]). It is deliberately **asymmetric**
//! and **delete-free** so a hostile or messy guest can never silently trash the
//! host:
//!
//! - `sync-vm` **pushes** the host cwd → the guest work dir with no confirmation
//!   (the source is the user's own tree). `.git` is pushed so an in-guest agent
//!   can commit/branch.
//! - `sync-host` **pulls** the guest work dir → the host cwd — the only direction
//!   that overwrites host files — behind a dry-run summary and a confirm prompt
//!   (all / interactive per-entry / no), or `--mode` to choose up front (for
//!   scripts: without a terminal, sync-host fails instead of asking). `.git` is **not** pulled unless
//!   `--sync-git`, so a guest repo can't clobber host history.
//!
//! Neither direction uses `--delete`: sync is additive/overwrite only.
//!
//! Both directions honor the cwd's `.gitignore` rules by default (ADR-0011),
//! and both ask the **host** git — the pull filters by the host's rules too,
//! by design: the host tree is the source of truth for what is worth
//! transferring (and the guest work dir has no `.gitignore` of its own,
//! ADR-0013), so the guest is never consulted. See [`gitignore_excludes`] for
//! why the patterns are anchored and what that means for a pull.

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};

use minnixsoda_common::git::git_bin;
use minnixsoda_common::ssh::{rsync_bin, ssh_rsh_command, tool_key_path, SshEndpoint};

/// Default guest work dir (on the persistent disk, bound to /var/work by the base
/// guest module — outside $HOME, and where an interactive login lands). Sync
/// operates on its contents.
pub(crate) const DEFAULT_REMOTE_DIR: &str = "/var/work/project";

/// Environment override for the guest work dir the git sync commands operate
/// on. The packaged tool never needs it (the guest's `minnixsoda-git-init`
/// owns the dir); it exists so the end-to-end sync tests can stand the guest
/// up in a temp dir instead of the real one.
const REMOTE_DIR_ENV: &str = "MINNIXSODA_GUEST_DIR";

/// The guest work dir the git sync commands use ([`DEFAULT_REMOTE_DIR`], or
/// `$MINNIXSODA_GUEST_DIR` when set — tests).
pub(crate) fn remote_dir() -> String {
    std::env::var(REMOTE_DIR_ENV).unwrap_or_else(|_| DEFAULT_REMOTE_DIR.to_string())
}

/// Options common to both directions, resolved from the CLI.
pub struct SyncArgs {
    pub vm: String,
    pub user: String,
    /// Extra `--exclude` patterns (applied both ways).
    pub excludes: Vec<String>,
    /// Pull `.git` too (default: push-only).
    pub sync_git: bool,
    /// `sync-host` only: what to pull, instead of asking.
    pub mode: Option<Mode>,
    /// Skip the cwd's `.gitignore` rules (default: applied, ADR-0011).
    pub no_gitignore: bool,
}

/// The remote rsync location `user@host:/dir/`, plus the ssh port for `-e`.
struct Remote {
    rsh: String,
    spec: String,
}

impl Remote {
    fn resolve(args: &SyncArgs) -> anyhow::Result<Remote> {
        let key = tool_key_path();
        if !key.exists() {
            anyhow::bail!(
                "tool SSH key {} is missing — start the VM once so it is generated",
                key.display()
            );
        }
        let ep = SshEndpoint::load(&args.vm)?;
        Ok(Remote {
            rsh: format!("{} -p {}", ssh_rsh_command(&args.vm), ep.port),
            // Trailing slash: operate on the *contents* of the work dir.
            spec: format!("{}@{}:{}/", args.user, ep.host, DEFAULT_REMOTE_DIR),
        })
    }
}

/// Render `--exclude=<pat>` args from a pattern list (pure).
fn exclude_args(patterns: &[String]) -> Vec<OsString> {
    patterns
        .iter()
        .map(|p| OsString::from(format!("--exclude={p}")))
        .collect()
}

/// The exclude patterns for the cwd's `.gitignore` rules, or `None` when the
/// cwd is not inside a git repo / git is unavailable / the flag disabled them.
///
/// Ask the host's git which paths its ignore rules match, then turn each into a
/// **root-anchored** `--exclude`. Both details matter:
///
/// - **Anchored.** rsync patterns without a leading `/` match at *any* depth, so
///   a bare `--exclude=target` would also drop `src/target/` — files git would
///   happily keep. A leading `/` restricts the match to the transfer root, which
///   is exactly git's own semantics for the paths we collected.
/// - **Host git, both directions — the pull included, by design.** `sync-host`
///   filters by the *host's* rules: the guest work dir has no `.gitignore`
///   of its own (the base module `git init`s the work dir but writes nothing
///   into it, ADR-0013), and sync treats the host tree as the source of
///   truth, so asking the guest would mean a round-trip plus a guest-side
///   failure mode for no gain. The rules are asked over the *host* tree's
///   paths, so a path that exists only in the guest (a `target/` built only
///   in the VM, say) has no host answer yet and is pulled; from the next
///   sync on it exists on the host and is filtered like anything else.
///
/// `git check-ignore` (rather than `git ls-files --others`, which only ever
/// lists files git would *add*) answers git's own question per path, index
/// included: a force-added file that matches a pattern is tracked, hence not
/// ignored, hence synced — exactly how `git status` treats it. And — unlike
/// rsync's own `--filter=':- .gitignore'` — it gets negation right: a
/// `!keep.log` re-including a file after `*.log` is honored, where rsync's
/// version drops both files.
///
/// `Some(vec![])` means "asked git, nothing is ignored"; `None` means there are
/// no rules to ask about.
pub fn gitignore_excludes(no_gitignore: bool) -> Option<Vec<String>> {
    if no_gitignore {
        return None;
    }
    if !in_repo() {
        return None;
    }
    Some(ignored_paths(&|paths| {
        query_git(std::path::Path::new("."), paths)
    }))
}

/// Is the cwd inside a git repo? `check-ignore` exits 128 outside one, which
/// would otherwise surface as a sync failure for a plain directory.
fn in_repo() -> bool {
    Command::new(git_bin())
        .args(["rev-parse", "--show-toplevel"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The production backend: feed `paths` to the host git's
/// `git check-ignore --stdin -z`, run in `dir` — the transfer root, since
/// git interprets `--stdin` paths relative to its own cwd.
fn query_git(dir: &std::path::Path, paths: &[String]) -> io::Result<CheckIgnored> {
    // `-z` terminates *input and output* records with NUL (it is not a
    // "make the output NUL-separated" flag), so the stdin side must be NUL
    // too — mixing the two makes git match nothing and report no ignores.
    // NUL-delimiting is what makes paths with spaces or newlines safe.
    //
    // No `--no-index`: with the index consulted, a force-added file that
    // matches a pattern is *not* reported — git never ignores tracked
    // files, and sync agrees (the file transfers).
    let mut input: Vec<u8> = Vec::with_capacity(paths.len() * 32);
    for p in paths {
        input.extend_from_slice(p.as_bytes());
        input.push(0);
    }
    let mut child = Command::new(git_bin())
        .args(["check-ignore", "--stdin", "-z"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(io::Error::other)?;
    // check-ignore streams matches while it reads, so stdin must be written
    // from a helper thread: writing everything before reading deadlocks
    // once the ignored output fills the stdout pipe (~64 KiB — one big
    // target/ is enough to hit it).
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || {
        // A broken pipe just means git exited early; the status check below
        // is what decides success.
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().map_err(io::Error::other)?;
    // Reap the writer; it always finishes (git consumes the input or the
    // pipe breaks).
    let _ = writer.join();
    Ok(CheckIgnored {
        code: out.status.code().unwrap_or(-1),
        paths: String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
    })
}

/// What `git check-ignore` reported back.
struct CheckIgnored {
    /// Exit code: git's tri-state, 0 = some ignored, 1 = none, >1 = error.
    code: i32,
    paths: Vec<String>,
}

/// Walk the cwd (minus `.git`) and return the root-anchored exclude patterns for
/// the paths git ignores. `query` is injected so the rule is testable without a
/// repo (mirrors [`plan_pull`]'s injected `ask`).
fn ignored_paths(query: &impl Fn(&[String]) -> io::Result<CheckIgnored>) -> Vec<String> {
    match ignored_unanchored(query, &walk_paths(std::path::Path::new("."))) {
        // A failing query must not be mistaken for "nothing is ignored" —
        // that would silently sync an ignored tree. Surface it instead.
        Err(e) => {
            eprintln!("warning: git check-ignore failed ({e}); syncing without .gitignore rules")
        }
        Ok(v) => return v.into_iter().map(|p| format!("/{p}")).collect(),
    }
    Vec::new()
}

/// The unanchored ignored paths (the `/` prefix is added by [`ignored_paths`],
/// which owns the policy; keeping it out lets the tests assert on git's own
/// output verbatim). `Err` on a code > 1.
fn ignored_unanchored(
    query: &impl Fn(&[String]) -> io::Result<CheckIgnored>,
    paths: &[String],
) -> io::Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let out = query(paths)?;
    if out.code > 1 {
        return Err(io::Error::other(format!(
            "git check-ignore exited {}",
            out.code
        )));
    }
    Ok(out.paths)
}

/// The cwd's paths, relative to it, in a stable order, skipping `.git` and its
/// contents. Trailing `/` marks directories so a whole tree can be pruned by
/// one pattern instead of one pattern per file. Symlinks are never followed
/// (`file_type()`, not `path().is_dir()`): rsync without `-L` transfers a
/// link as a link, so the target's paths never appear in the transfer — and
/// a `result -> /nix/store/...` link must not be walked into the store.
fn walk_paths(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue; // unreadable subtree: leave it to rsync's own errors
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let path = dir.join(name);
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            // `file_type()` does not follow symlinks (`path().is_dir()` would).
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                out.push(format!("{rel}/"));
                stack.push(path);
            } else {
                out.push(rel);
            }
        }
    }
    out.sort();
    out
}

/// `soda sync-vm`: push the host cwd into the guest work dir. No confirmation
/// (the source is the user's own tree); `.git` is included.
pub fn sync_vm(args: &SyncArgs) -> anyhow::Result<()> {
    let remote = Remote::resolve(args)?;
    let excludes = effective_excludes(args);
    // `.git` is pushed, so it is not excluded here (unlike the pull).
    let mut argv: Vec<OsString> = vec![
        "-a".into(),
        // Create the remote work dir (and parents) if this is the first push.
        "--mkpath".into(),
        "-e".into(),
        remote.rsh.clone().into(),
    ];
    argv.extend(exclude_args(&excludes));
    argv.push("./".into());
    argv.push(remote.spec.clone().into());

    println!("sync-vm: pushing ./ -> {}", remote.spec);
    run_rsync(&argv)
}

/// The `--exclude` patterns both directions share: the user's `--exclude`s plus
/// the cwd's `.gitignore` rules unless `--dont-use-gitignore` was passed.
fn effective_excludes(args: &SyncArgs) -> Vec<String> {
    let mut excludes = args.excludes.clone();
    if let Some(gi) = gitignore_excludes(args.no_gitignore) {
        excludes.extend(gi);
    }
    excludes
}

/// `soda sync-host`: pull the guest work dir into the host cwd, carefully.
pub fn sync_host(args: &SyncArgs) -> anyhow::Result<()> {
    let remote = Remote::resolve(args)?;

    // `.git` is push-only: excluded on pull unless the user opts in. The
    // ignore rules come from the host cwd (see [`gitignore_excludes`]), so a
    // guest-only `.gitignore` never filters a pull.
    let mut excludes = effective_excludes(args);
    if !args.sync_git {
        excludes.push(".git".to_string());
    }

    // Dry run first: list exactly what a real pull would change.
    let dry = pull_argv(&remote, &excludes, /*dry_run=*/ true, &[]);
    let out = capture_rsync(&dry)?;
    let all_changes = parse_changes(&out);

    // Filter out metadata-only changes (timestamps, permissions) that don't
    // reflect actual content differences — rsync -a flags these because dir
    // mtimes drift between host and guest even when files are identical.
    let changes: Vec<String> = all_changes
        .iter()
        .filter(|(_, code)| is_content_change(code))
        .map(|(path, _)| path.clone())
        .collect();

    if changes.is_empty() {
        println!(
            "sync-host: host cwd is already up to date with {}",
            remote.spec
        );
        return Ok(());
    }

    println!(
        "sync-host: pulling {} -> ./  (host files may be overwritten)",
        remote.spec
    );
    println!("{} path(s) would change:", changes.len());
    for c in &changes {
        println!("    {c}");
    }

    let mode = match args.mode {
        Some(m) => m,
        None => prompt_mode()?,
    };
    if mode == Mode::Interactive && !io::stdin().is_terminal() {
        anyhow::bail!(
            "interactive mode asks about each path, but stdin is not a terminal; \
             use --mode all or --mode no"
        );
    }
    match mode {
        Mode::No => {
            println!("aborted; no files changed.");
            Ok(())
        }
        Mode::All => {
            let argv = pull_argv(&remote, &excludes, false, &[]);
            run_rsync(&argv)
        }
        Mode::Interactive => {
            let Some(extra) = plan_pull(&changes, &mut ask_stdin) else {
                println!("aborted; no files changed.");
                return Ok(());
            };
            if extra.len() == changes.len() {
                println!("all entries declined; no files changed.");
                return Ok(());
            }
            let argv = pull_argv(&remote, &excludes, false, &extra);
            run_rsync(&argv)
        }
    }
}

/// Build a pull argv (remote -> cwd). `extra_excludes` are the per-entry
/// declines from interactive mode. Pure.
fn pull_argv(
    remote: &Remote,
    excludes: &[String],
    dry_run: bool,
    extra_excludes: &[String],
) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec!["-a".into()];
    if dry_run {
        // `-i` itemizes changes; `%i %n` prints the change code and path per line.
        // Change codes like `>f+++++++` (new file), `>f.st.....` (content changed),
        // `.f.........` (identical) let us distinguish real changes from metadata-only.
        argv.push("-n".into());
        argv.push("-i".into());
        argv.push("--out-format=%i %n".into());
    }
    argv.push("-e".into());
    argv.push(remote.rsh.clone().into());
    argv.extend(exclude_args(excludes));
    argv.extend(exclude_args(extra_excludes));
    argv.push(remote.spec.clone().into());
    argv.push("./".into());
    argv
}

/// Parse the `--out-format=%i %n` dry-run output into a list of changed paths
/// with their itemize change codes. Pure.
fn parse_changes(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        // Defensive: drop the odd non-path notice rsync may emit.
        .filter(|l| !l.starts_with("created directory") && !l.starts_with("sent "))
        .filter_map(|l| {
            // Split on first space: itemize code, then path.
            let (code, path) = l.split_once(' ')?;
            Some((path.to_string(), code.to_string()))
        })
        .collect()
}

/// Check whether an rsync itemize change code indicates a real content or
/// structural change (not just metadata like timestamps or permissions).
///
/// Itemize codes are 11 characters: `YXcstpoguax`. Positions that indicate
/// real changes:
/// - Position 0 (Y): `>` or `<` means an item is being transferred.
/// - Position 3 (`c`): checksum differs — content changed.
/// - Position 4 (`s`): size differs — content likely changed.
/// - Position 10 (`+`): item is new.
///   Purely metadata changes (`t`, `p`, `o`, `g`, `a`, `x`) should be filtered out.
fn is_content_change(code: &str) -> bool {
    // The itemize code is like `>f+++++++`, `>f.st.....`, `.f........`, etc.
    // Positions: Y(0) X(1) c(2) s(3) t(4) p(5) o(6) g(7) u(8) a(9) x(10)
    // Plus new/deleted markers appear as `+` / `-` in positions 3-10.
    let chars: Vec<char> = code.chars().collect();
    if chars.len() < 2 {
        return false;
    }
    // Check the flag positions (3-10) for content-affecting changes:
    // `c` = checksum differs, `s` = size differs, `+` = item is new.
    for &flag in chars.get(3..).unwrap_or(&[]) {
        if flag == 'c' || flag == 's' || flag == '+' {
            return true;
        }
    }
    false
}

/// What `sync-host` pulls: chosen at the prompt, or up front with `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// pull every changed path
    All,
    /// ask for each changed path (needs a terminal)
    Interactive,
    /// pull nothing, only show what would change
    No,
}

/// A single interactive answer.
enum Answer {
    Yes,
    No,
    Quit,
}

/// Walk the change list, asking `ask` per entry, and return the `--exclude`
/// patterns for everything declined (so a real pull transfers the rest). A
/// declined **directory** suppresses its children (they are auto-declined
/// without prompting). Returns `None` if the user quit (abort the whole pull).
/// Pure over the injected `ask`, so it is unit-tested without stdin.
fn plan_pull(paths: &[String], ask: &mut impl FnMut(&str) -> Answer) -> Option<Vec<String>> {
    let mut excludes = Vec::new();
    let mut declined_dirs: Vec<String> = Vec::new();
    for p in paths {
        if declined_dirs.iter().any(|d| p.starts_with(d)) {
            // Already covered by an excluded ancestor directory.
            continue;
        }
        match ask(p) {
            Answer::Yes => {}
            Answer::No => {
                // Anchor the exclude to the transfer root; strip the trailing
                // slash so the pattern matches the dir itself (stopping recursion).
                excludes.push(format!("/{}", p.trim_end_matches('/')));
                if p.ends_with('/') {
                    declined_dirs.push(p.clone());
                }
            }
            Answer::Quit => return None,
        }
    }
    Some(excludes)
}

/// Prompt for the pull mode on stdin. Without a terminal nobody can answer
/// (a stdin that never closes would wait forever), so that is an error
/// pointing at `--mode`.
fn prompt_mode() -> io::Result<Mode> {
    if !io::stdin().is_terminal() {
        return Err(io::Error::other(
            "sync-host asks what to pull, but stdin is not a terminal; \
             pass --mode all, --mode no, or run it in a terminal",
        ));
    }
    loop {
        print!("Pull? [a]ll / [i]nteractive / [N]o: ");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(Mode::No); // EOF
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "a" | "all" => return Ok(Mode::All),
            "i" | "interactive" => return Ok(Mode::Interactive),
            "" | "n" | "no" => return Ok(Mode::No),
            _ => println!("please answer a, i, or n."),
        }
    }
}

/// Per-entry prompt for interactive mode.
fn ask_stdin(path: &str) -> Answer {
    loop {
        print!("  pull {path}? [y/N/q]: ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            return Answer::Quit; // EOF = stop
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Answer::Yes,
            "" | "n" | "no" => return Answer::No,
            "q" | "quit" => return Answer::Quit,
            _ => println!("  please answer y, n, or q."),
        }
    }
}

/// Run rsync inheriting stdio, mapping a non-zero exit to an error.
fn run_rsync(argv: &[OsString]) -> anyhow::Result<()> {
    let status = Command::new(rsync_bin())
        .args(argv)
        .status()
        .map_err(|e| anyhow::anyhow!("running rsync: {e}"))?;
    if !status.success() {
        anyhow::bail!("rsync failed ({status})");
    }
    Ok(())
}

/// Run rsync capturing stdout (for the dry-run listing); stderr passes through.
fn capture_rsync(argv: &[OsString]) -> anyhow::Result<String> {
    let out = Command::new(rsync_bin())
        .args(argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| anyhow::anyhow!("running rsync: {e}"))?;
    if !out.status.success() {
        anyhow::bail!("rsync dry-run failed ({})", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote() -> Remote {
        Remote {
            rsh: "ssh -F /dev/null -p 2222".into(),
            spec: "root@127.0.0.1:/var/work/project/".into(),
        }
    }

    fn strs(argv: &[OsString]) -> Vec<String> {
        argv.iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect()
    }

    /// A `query` stub answering with a fixed ignore set and exit code.
    fn query_with<'a>(
        code: i32,
        ignored: &'a [&'a str],
    ) -> impl Fn(&[String]) -> io::Result<CheckIgnored> + 'a {
        let owned: Vec<String> = ignored.iter().map(|s| s.to_string()).collect();
        move |_| {
            Ok(CheckIgnored {
                code,
                paths: owned.clone(),
            })
        }
    }

    /// A fresh temp git repo for the tests that exercise the real `query_git`
    /// (it needs a repo to answer at all). `None` when git is unavailable, so
    /// those tests skip instead of failing.
    fn temp_repo(tag: &str) -> Option<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("minnixsoda-sync-{tag}"));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).ok()?;
        let ok = Command::new(git_bin())
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            Some(dir)
        } else {
            eprintln!("skipping: git unavailable");
            None
        }
    }

    #[test]
    fn walk_paths_does_not_follow_symlinks() {
        // A `result -> /nix/store/...`-style link is one path to ask git about,
        // not a tree to walk: rsync (no `-L`) transfers the link itself, so the
        // target's contents never appear in the transfer — and the target can
        // be arbitrarily large.
        let dir = std::env::temp_dir().join("minnixsoda-sync-walk-symlink-test");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a.txt"), "").unwrap();
        std::os::unix::fs::symlink("sub", dir.join("link")).unwrap();
        let paths = walk_paths(&dir);
        assert!(paths.contains(&"link".to_string()));
        assert!(!paths.iter().any(|p| p.starts_with("link/")));
        assert!(paths.contains(&"sub/a.txt".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn query_git_does_not_ignore_tracked_files() {
        // No `--no-index`: check-ignore consults the index, so a force-added
        // file matching an ignore pattern is NOT reported — git never ignores
        // tracked files, and sync must agree (the file transfers).
        let Some(dir) = temp_repo("tracked") else {
            return;
        };
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(dir.join("tracked.log"), "").unwrap();
        std::fs::write(dir.join("untracked.log"), "").unwrap();
        let added = Command::new(git_bin())
            .args(["add", "-f", "tracked.log"])
            .current_dir(&dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(added, "git add -f must work for this test to mean anything");
        let out = query_git(
            &dir,
            &["tracked.log".to_string(), "untracked.log".to_string()],
        )
        .unwrap();
        assert_eq!(out.code, 0); // something IS ignored
        assert_eq!(out.paths, vec!["untracked.log".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn query_git_drains_output_while_writing_input() {
        // Regression: check-ignore streams matches as it reads, so writing
        // all of stdin before reading stdout deadlocks once the ignored
        // output fills the pipe (~64 KiB) — one big target/ hits that. Run
        // the query under a deadline so a regression fails, not hangs.
        let Some(dir) = temp_repo("pipes") else {
            return;
        };
        std::fs::write(dir.join(".gitignore"), "big/\n").unwrap();
        std::fs::create_dir_all(dir.join("big")).unwrap();
        for i in 0..12_000 {
            std::fs::write(dir.join("big").join(format!("f{i:05}.txt")), b"").unwrap();
        }
        let paths = walk_paths(&dir);
        // Enough ignored bytes to overflow the ~64 KiB stdout pipe while stdin
        // is still unwritten (>2x capacity is the deterministic-deadlock
        // precondition for the old write-everything-first code).
        assert!(
            paths.iter().map(|p| p.len() + 1).sum::<usize>() > 128 * 1024,
            "fixture must overflow the pipe buffers"
        );
        let expected = paths.len() - 1; // everything but .gitignore

        let (tx, rx) = std::sync::mpsc::channel();
        let qdir = dir.clone();
        std::thread::spawn(move || {
            let _ = tx.send(query_git(&qdir, &paths));
        });
        let out = rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("query_git stalled (deadlock regression?)")
            .expect("query_git failed");
        assert_eq!(out.code, 0);
        assert_eq!(out.paths.len(), expected);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gitignore_excludes_anchors_every_pattern_to_the_transfer_root() {
        // A bare `--exclude=target` matches at any depth and would drop
        // `src/target/`; the `/` prefix keeps the match at the root, which is
        // git's own semantics for these paths.
        let q = query_with(0, &["target", "build"]);
        let excludes = ignored_paths(&q);
        assert_eq!(excludes, vec!["/target".to_string(), "/build".to_string()]);
        assert!(excludes.iter().all(|e| e.starts_with('/')));
    }

    #[test]
    fn gitignore_excludes_keeps_directories_as_single_patterns() {
        // Trailing slashes make rsync prune a whole tree with one pattern.
        let q = query_with(0, &["target/"]); // walk_paths marks dirs this way
        let excludes = ignored_paths(&q);
        assert_eq!(excludes, vec!["/target/".to_string()]);
    }

    #[test]
    fn gitignore_excludes_is_empty_when_nothing_is_ignored() {
        // Exit 1 is git's "nothing ignored", not an error.
        let q = query_with(1, &[]);
        assert!(ignored_paths(&q).is_empty());
    }

    #[test]
    fn gitignore_excludes_falls_back_to_no_rules_on_a_git_failure() {
        // Exit > 1 is a real failure: warn and sync everything rather than
        // silently dropping a tree, and never panic.
        let q = query_with(128, &[]);
        assert!(ignored_paths(&q).is_empty());
    }

    #[test]
    fn gitignore_excludes_skips_the_query_for_an_empty_tree() {
        // No paths -> no subprocess, so an empty cwd can't error out.
        let q = query_with(128, &["should-not-appear"]);
        assert!(ignored_unanchored(&q, &[]).unwrap().is_empty());
    }

    #[test]
    fn walk_paths_skips_git_and_marks_dirs() {
        let dir = std::env::temp_dir().join("minnixsoda-sync-walk-test");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("b.txt"), "").unwrap();
        std::fs::write(dir.join("sub/a.txt"), "").unwrap();
        let paths = walk_paths(&dir);
        assert!(paths.contains(&"b.txt".to_string()));
        assert!(paths.contains(&"sub/".to_string()));
        assert!(paths.contains(&"sub/a.txt".to_string()));
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn walk_paths_never_walks_into_git() {
        // `.git` is pushed as a unit by rsync, so walking it would only add
        // thousands of object paths to the query for nothing.
        let dir = std::env::temp_dir().join("minnixsoda-sync-walk-git-test");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join(".git/objects/ab")).unwrap();
        std::fs::write(dir.join(".git/objects/ab/cd"), "").unwrap();
        std::fs::write(dir.join("keep.txt"), "").unwrap();
        let paths = walk_paths(&dir);
        assert!(paths.contains(&"keep.txt".to_string()));
        assert!(paths.iter().all(|p| !p.contains("objects")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn excluded_patterns_keep_odd_characters_intact() {
        // A path with a space or a newline is a legal rsync `--exclude`; the
        // `/` anchoring must not corrupt it.
        let q = query_with(0, &["a b", "c\nd"]);
        assert_eq!(
            ignored_paths(&q),
            vec!["/a b".to_string(), "/c\nd".to_string()]
        );
    }

    #[test]
    fn dont_use_gitignore_disables_the_rules_entirely() {
        // The flag short-circuits before touching git, so it is `None` even in
        // a repo; everything else in the list is the user's own excludes.
        assert!(gitignore_excludes(true).is_none());
    }

    #[test]
    fn effective_excludes_merges_user_patterns_with_gitignore_rules() {
        let args = SyncArgs {
            vm: "web".into(),
            user: "root".into(),
            excludes: vec!["scratch/".into()],
            sync_git: true,
            mode: None,
            no_gitignore: true,
        };
        // With the flag on, only the user's own patterns survive.
        assert_eq!(effective_excludes(&args), vec!["scratch/".to_string()]);
    }

    #[test]
    fn pull_dry_run_lists_paths_and_excludes_git() {
        let argv = strs(&pull_argv(&remote(), &[".git".into()], true, &[]));
        assert!(argv.contains(&"-n".to_string()));
        assert!(argv.contains(&"-i".to_string()));
        assert!(argv.contains(&"--out-format=%i %n".to_string()));
        assert!(argv.contains(&"--exclude=.git".to_string()));
        // remote (src) precedes local (dest).
        let src = argv.iter().position(|a| a.starts_with("root@")).unwrap();
        let dst = argv.iter().position(|a| a == "./").unwrap();
        assert!(src < dst);
        // Never deletes.
        assert!(!argv.iter().any(|a| a.contains("--delete")));
    }

    #[test]
    fn real_pull_drops_dry_run_flags_and_adds_interactive_excludes() {
        let argv = strs(&pull_argv(&remote(), &[], false, &["/secret".into()]));
        assert!(!argv.contains(&"-n".to_string()));
        assert!(!argv.iter().any(|a| a.starts_with("--out-format")));
        assert!(argv.contains(&"--exclude=/secret".to_string()));
    }

    #[test]
    fn parse_changes_keeps_paths_drops_noise() {
        let out = ">f+++++++ src/main.rs\n>fst..... dir/\n\ncreated directory /var/work\nsent 123 bytes\n";
        let result = parse_changes(out);
        assert_eq!(
            result,
            vec![
                ("src/main.rs".to_string(), ">f+++++++".to_string()),
                ("dir/".to_string(), ">fst.....".to_string()),
            ]
        );
    }

    #[test]
    fn is_content_change_detects_real_vs_metadata() {
        // New file: all plus signs (content is new).
        assert!(is_content_change(">f+++++++"));
        // Content differs (checksum).
        assert!(is_content_change(">f.c......"));
        // Size differs — this IS a real change.
        assert!(is_content_change(">f.s......"));
        // Size AND time differ — real change.
        assert!(is_content_change(">f.st....."));
        // Metadata only (timestamp only): should NOT be reported.
        assert!(!is_content_change(">f.t......"));
        assert!(!is_content_change(".f........"));
        // Directory timestamp-only change (the common false positive).
        assert!(!is_content_change(".d.t......"));
        assert!(!is_content_change(">d.tp....."));
        // New directory.
        assert!(is_content_change(">d+++++++"));
        // Checksum differs on a directory (structural change).
        assert!(is_content_change(">d.c......"));
    }

    #[test]
    fn plan_pull_declined_dir_suppresses_children() {
        let paths = vec![
            "keep.txt".to_string(),
            "skip/".to_string(),
            "skip/a.txt".to_string(),
            "skip/nested/b.txt".to_string(),
            "also_keep.txt".to_string(),
        ];
        // Decline the directory; accept the two top-level files. Children of the
        // declined dir must never be asked (assert via a counter).
        let mut asked = Vec::new();
        let mut ask = |p: &str| {
            asked.push(p.to_string());
            if p == "skip/" {
                Answer::No
            } else {
                Answer::Yes
            }
        };
        let excludes = plan_pull(&paths, &mut ask).unwrap();
        assert_eq!(excludes, vec!["/skip".to_string()]);
        // Only the two files and the dir were prompted — never the children.
        assert_eq!(asked, vec!["keep.txt", "skip/", "also_keep.txt"]);
    }

    #[test]
    fn plan_pull_quit_aborts() {
        let paths = vec!["a".to_string(), "b".to_string()];
        let mut ask = |p: &str| if p == "a" { Answer::Quit } else { Answer::Yes };
        assert!(plan_pull(&paths, &mut ask).is_none());
    }
}
