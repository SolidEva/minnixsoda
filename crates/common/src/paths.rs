//! XDG-based runtime/persistent layout (ADR-0007/0008). All state is per-user;
//! nothing is written outside these directories.

use std::path::{Path, PathBuf};

/// `$XDG_RUNTIME_DIR/sodabox/` — the root that holds every VM's runtime dir.
/// Falls back to `/run/user/<uid>` semantics via `$XDG_RUNTIME_DIR`, then `/tmp`.
pub fn runtime_root() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("sodabox")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/` — control.sock, pid, console/chv/passt socks.
pub fn runtime_dir(vm: &str) -> PathBuf {
    runtime_root().join(vm)
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/ssh.endpoint` — the live `host:port` the SSH
/// forward listens on (ADR-0011). Written by the supervisor once the
/// host-loopback listener is bound; read by `soda ssh`/`sync`.
pub fn ssh_endpoint_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("ssh.endpoint")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/control.sock` — the control + event socket
/// the supervisor exposes (ADR-0007).
pub fn control_sock_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("control.sock")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/pid` — the host-side supervisor process pid
/// (ADR-0007 layout). Written while the VM is running; removed by clean
/// teardown and stale sweeps.
pub fn pid_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("pid")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/passt.sock` — passt vhost-user socket (the
/// netns child binds it).
pub fn passt_sock_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("passt.sock")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/chv-api.sock` — cloud-hypervisor API socket
/// (short name stays under SUN_LEN; used for the clean ACPI power-off).
pub fn chv_api_sock_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("chv-api.sock")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/console.log` — guest serial console.
pub fn console_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("console.log")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/supervisor.log` — the detached supervisor's
/// stdout/stderr when started in the background (ADR-0007: "detached/background
/// start by default"). Recreated fresh each boot after the runtime dir is wiped;
/// the launcher tails it to surface a start failure.
pub fn supervisor_log_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("supervisor.log")
}

/// `$XDG_RUNTIME_DIR/sodabox/<vm>/config.img` — the read-only guest config disk
/// built at start (ADR-0011). Rebuilt every launch.
pub fn config_img_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("config.img")
}

/// Remove the VM's entire runtime dir if it exists, ignoring the case where it
/// is already gone. A VM needs none of its runtime state once stopped, so this
/// is how a boot starts clean and a clean teardown ends: stale sockets from an
/// unclean shutdown (a cloud-hypervisor `--api-socket` bind, a passt vhost-user
/// bind, or `bind()` on control.sock) are what block a restart, and wiping the
/// whole dir removes them all at once (ADR-0007: "cleanup of stale runtime
/// dirs after unclean shutdown").
pub fn wipe_runtime_dir(vm: &str) -> std::io::Result<()> {
    remove_dir_quiet(&runtime_dir(vm))
}

/// Best-effort recursive removal of `dir`; `NotFound` is a success (an already
/// clean runtime dir is the common case).
pub fn remove_dir_quiet(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `$XDG_DATA_HOME/sodabox/` — the root that holds every VM's data dir.
/// Falls back to `$HOME/.local/share`.
pub fn data_root() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("sodabox")
}

/// `$XDG_DATA_HOME/sodabox/<vm>/` — data.img, policy.toml, meta.toml.
pub fn data_dir(vm: &str) -> PathBuf {
    data_root().join(vm)
}

/// `$XDG_DATA_HOME/sodabox/<vm>/events.log` — the persisted event stream for
/// post-hoc audit and `soda logs` (ADR-0009). Lives in the
/// persistent data dir (not the wiped runtime dir) so it survives VM restarts;
/// newline-delimited JSON [`crate::event::Event`] records.
pub fn event_log_path(vm: &str) -> PathBuf {
    data_dir(vm).join("events.log")
}

/// The single rotated-out predecessor of [`event_log_path`] (`events.log.1`),
/// kept so a long-lived VM's audit trail is bounded to two files rather than
/// growing without limit.
pub fn event_log_prev_path(vm: &str) -> PathBuf {
    data_dir(vm).join("events.log.1")
}

/// `$XDG_CONFIG_HOME/sodabox/` — user-owned config. Falls back to `$HOME/.config`.
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("sodabox")
}

/// `$XDG_CONFIG_HOME/sodabox/guests/` — one `<vm>/` dir per VM. Guests live
/// in their own subtree, so every other top-level config dir (`shared/`,
/// `profiles/`, `providers/`, `dotfiles/`) is just a neighbor of `guests/`, not
/// a peer of any VM — no VM name can collide with one.
pub fn guests_root() -> PathBuf {
    config_dir().join("guests")
}

/// `$XDG_CONFIG_HOME/sodabox/profiles/` — vendor and user policy profiles
/// (ADR-0015), one `<name>.toml` each.
pub fn profiles_dir() -> PathBuf {
    config_dir().join("profiles")
}

/// `$XDG_CONFIG_HOME/sodabox/profiles/<name>.toml`. `name` must already have
/// passed [`crate::profile::validate_name`].
pub fn profile_path(name: &str) -> PathBuf {
    profiles_dir().join(format!("{name}.toml"))
}

/// `$XDG_CONFIG_HOME/sodabox/providers/` — inference providers (ADR-0020), one
/// `<name>.toml` each. Host-wide; never copied into a VM.
pub fn providers_dir() -> PathBuf {
    config_dir().join("providers")
}

/// `$XDG_CONFIG_HOME/sodabox/providers/<name>.toml`. `name` must already have
/// passed [`crate::provider::validate_name`].
pub fn provider_path(name: &str) -> PathBuf {
    providers_dir().join(format!("{name}.toml"))
}

/// `$XDG_DATA_HOME/sodabox/<vm>/quota.jsonl` — the VM's token quota ledger
/// (ADR-0020). In the data dir, out of the guest's reach.
pub fn quota_ledger_path(vm: &str) -> PathBuf {
    data_dir(vm).join("quota.jsonl")
}

/// `$XDG_CONFIG_HOME/sodabox/dotfiles/` — dotfile collections (ADR-0019), one
/// folder each.
pub fn dotfiles_dir() -> PathBuf {
    config_dir().join("dotfiles")
}

/// `$XDG_DATA_HOME/sodabox/<vm>/dotfiles/` — the VM's own copy of its merged
/// collections, written at `create` and shipped on the config disk (ADR-0019).
pub fn vm_dotfiles_dir(vm: &str) -> PathBuf {
    data_dir(vm).join("dotfiles")
}

/// The shared, editable guest input (ADR-0012): `configuration.nix` + `npins/`.
pub fn shared_guest_dir() -> PathBuf {
    config_dir().join("shared")
}

/// `$XDG_CONFIG_HOME/sodabox/guests/<vm>/` — the VM's user-owned config: its
/// guest input, which shadows the shared default.
pub fn vm_config_dir(vm: &str) -> PathBuf {
    guests_root().join(vm)
}

/// The guest input dir sodabox builds for `vm`: the VM's own if it has a
/// `configuration.nix`, else the shared default (ADR-0012).
pub fn resolve_guest_dir(vm: &str) -> PathBuf {
    let over = vm_config_dir(vm);
    if over.join("configuration.nix").is_file() {
        over
    } else {
        shared_guest_dir()
    }
}

/// Environment override for the definitions root (ADR-0022), like the other
/// `SODABOX_*` knobs. This is also how the NixOS test points the CLI at a
/// fixture instead of the host's `/etc`.
const SYSTEM_DIR_ENV: &str = "SODABOX_SYSTEM_DIR";

/// `/etc/sodabox` — the **definitions root** (ADR-0022): what the NixOS host
/// module renders, symlinked from the host store by `environment.etc`, so a
/// switch is atomic and everything under it is read-only. Host config, not
/// state: sodabox never writes here.
pub fn system_root() -> PathBuf {
    std::env::var_os(SYSTEM_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/sodabox"))
}

/// `<system_root>/vms/` — the parent of every declared VM's definition dir
/// (ADR-0022). [`crate::definition::VmDefinition::list`] scans this; a
/// missing dir just means nothing is declared.
pub fn vm_definitions_root() -> PathBuf {
    system_root().join("vms")
}

/// `<system_root>/vms/<vm>/` — the read-only definition dir of a VM declared
/// in the host config (ADR-0022): `definition.toml` and the generated `guest/`
/// input. A declared VM takes its shape and guest from here while its mutable
/// state stays in the data dir; `rm` deletes the data dir only.
pub fn vm_definition_dir(vm: &str) -> PathBuf {
    vm_definitions_root().join(vm)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A runtime-dir name unique to this test process; `sodabox <pid>` dirs are
    /// ours alone, so `wipe_runtime_dir` can be exercised against the real
    /// (pid-scoped) layout without racing other test binaries.
    fn test_vm(suffix: &str) -> String {
        format!("test{}-{suffix}", std::process::id())
    }

    #[test]
    fn runtime_dir_lives_under_runtime_root() {
        let dir = runtime_dir("vm1");
        let root = runtime_root();
        assert!(dir.starts_with(&root), "{dir:?} not under {root:?}");
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("vm1")));
    }

    #[test]
    fn runtime_files_are_named_per_adr0007() {
        let vm = "vm1";
        for (f, name) in [
            (control_sock_path(vm), "control.sock"),
            (pid_path(vm), "pid"),
            (passt_sock_path(vm), "passt.sock"),
            (chv_api_sock_path(vm), "chv-api.sock"),
            (console_path(vm), "console.log"),
            (supervisor_log_path(vm), "supervisor.log"),
            (config_img_path(vm), "config.img"),
            (ssh_endpoint_path(vm), "ssh.endpoint"),
        ] {
            assert_eq!(f.file_name().and_then(|n| n.to_str()), Some(name));
            assert!(f.starts_with(runtime_dir(vm)), "{f:?} not in runtime dir");
        }
    }

    #[test]
    fn wipe_removes_runtime_dir_and_is_idempotent() {
        let vm = test_vm("wipe");
        let dir = runtime_dir(&vm);
        // Simulate stale leftovers from an unclean shutdown.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(control_sock_path(&vm), b"").unwrap();
        std::fs::write(chv_api_sock_path(&vm), b"").unwrap();
        std::fs::write(passt_sock_path(&vm), b"").unwrap();
        std::fs::write(pid_path(&vm), "1234").unwrap();
        assert!(dir.exists());

        wipe_runtime_dir(&vm).unwrap();
        assert!(!dir.exists());
        // A second wipe (already clean) is a success, not an error.
        wipe_runtime_dir(&vm).unwrap();
        let _ = remove_dir_quiet(&dir);
    }

    #[test]
    fn wipe_survives_a_missing_runtime_root() {
        let vm = test_vm("missing");
        assert!(remove_dir_quiet(&runtime_dir(&vm)).is_ok());
    }

    /// Tests that touch `SODABOX_SYSTEM_DIR` take this lock: they mutate
    /// process-global state, and the tests in this binary run in parallel.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn system_root_defaults_to_etc_sodabox() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(SYSTEM_DIR_ENV);
        assert_eq!(system_root(), PathBuf::from("/etc/sodabox"));
    }

    #[test]
    fn vm_definition_dir_lives_under_the_definitions_root() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(SYSTEM_DIR_ENV);
        let vms = vm_definitions_root();
        assert_eq!(vms, PathBuf::from("/etc/sodabox/vms"));
        let dir = vm_definition_dir("agent");
        assert!(dir.starts_with(&vms), "{dir:?} not under {vms:?}");
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("agent")));
    }

    #[test]
    fn system_dir_env_overrides_the_definitions_root() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var(SYSTEM_DIR_ENV, "/tmp/definitions-fixture");
        assert_eq!(system_root(), PathBuf::from("/tmp/definitions-fixture"));
        assert_eq!(
            vm_definition_dir("agent"),
            PathBuf::from("/tmp/definitions-fixture/vms/agent")
        );
        std::env::remove_var(SYSTEM_DIR_ENV);
    }
}
