//! Git-native host↔guest sync transport (ADR-0013). The host's git treats the
//! VM as a remote via git's `ext::` helper, which re-invokes `minnixsoda
//! git-proxy` once per push/fetch — so, unlike a baked-in `ssh://` URL, the
//! remote URL hard-codes no port and cannot go stale: the live endpoint is read
//! from the VM's runtime dir on every push/fetch ([`crate::ssh::SshEndpoint`],
//! ADR-0011), which also makes "VM not running" a real error message
//! rather than a connection refused.

use std::ffi::OsString;

/// Environment override for the `git` binary (pinned on PATH by the
/// packaging wrapper, ADR-0010). Defaults to `git`.
const GIT_ENV: &str = "MINNIXSODA_GIT";

/// The `git` binary to drive (`$MINNIXSODA_GIT` or `git`).
pub fn git_bin() -> OsString {
    std::env::var_os(GIT_ENV).unwrap_or_else(|| "git".into())
}

/// The `ext::` URL minnixsoda configures for VM `vm`/user `user`. Per
/// git-remote-ext(1): command and arguments are split on *unescaped* spaces
/// (no shell involved — quoting does nothing), and `%S` is substituted with
/// the long service name (`git-upload-pack`/`git-receive-pack`) wherever it
/// appears — git does **not** append it as an extra trailing argument on its
/// own, so the placeholder must be given explicitly.
pub fn remote_ext_url(vm: &str, user: &str) -> String {
    format!(
        "ext::soda git-proxy {} --user {} %S",
        remote_ext_escape(vm),
        remote_ext_escape(user)
    )
}

/// The remote refspec `soda git push` pins per invocation: the branch lands in
/// the guest's `refs/heads/*`, checked out in place by the guest's
/// `receive.denyCurrentBranch = updateInstead` (ADR-0023). Forced, like the
/// `host/*` mirror it replaces: the branch only ever holds the host's history,
/// so a rebased host branch just replaces the guest's copy of it.
pub fn sync_push_refspec(branch: &str) -> String {
    format!("+refs/heads/{branch}:refs/heads/{branch}")
}

/// A git ref name, validated the same way the guest's init script validates a
/// remote name: no leading `-`, no ASCII control characters, no `..`, no space,
/// no `~^:?*[`, and not ending in `.` or `/` (the rules `git check-ref-format`
/// enforces). Branch names are the one piece of these command lines a user
/// types, and they are spliced into both ssh-side and local git argv.
pub fn validate_branch(branch: &str) -> Result<(), String> {
    let ok = !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.ends_with('/')
        && !branch.ends_with('.')
        && !branch.ends_with(".lock")
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.contains('@')
        && !branch
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '['));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid branch name '{branch}': use a plain branch name \
             (no leading '-', '..', '@', spaces, or ~^:?*[ characters)"
        ))
    }
}

/// Escapes `s` per git-remote-ext(1)'s own grammar: `%` must become `%%` and
/// a literal space must become `% ` (percent order matters — escaping `%`
/// first means the `%` introduced by the space rule is never re-escaped).
fn remote_ext_escape(s: &str) -> String {
    s.replace('%', "%%").replace(' ', "% ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_ext_url_carries_vm_and_user_and_ends_with_service_placeholder() {
        let url = remote_ext_url("web", "dev");
        assert_eq!(url, "ext::soda git-proxy web --user dev %S");
    }

    #[test]
    fn remote_ext_escape_protects_percent_and_space() {
        assert_eq!(remote_ext_escape("100%"), "100%%");
        assert_eq!(remote_ext_escape("a b"), "a% b");
        assert_eq!(remote_ext_escape("a% b"), "a%%% b");
    }

    #[test]
    fn sync_refspecs_target_heads_and_vm_namespaces() {
        assert_eq!(
            sync_push_refspec("main"),
            "+refs/heads/main:refs/heads/main"
        );
    }

    #[test]
    fn validate_branch_accepts_ordinary_names_and_rejects_odd_ones() {
        assert!(validate_branch("main").is_ok());
        assert!(validate_branch("feat/a-b_c1").is_ok());
        assert!(validate_branch("").is_err());
        assert!(validate_branch("-x").is_err()); // argv injection
        assert!(validate_branch("a..b").is_err());
        assert!(validate_branch("a b").is_err());
        assert!(validate_branch("feat@{u}").is_err());
        assert!(validate_branch("main.lock").is_err());
        assert!(validate_branch("a\u{7f}b").is_err());
    }
}
