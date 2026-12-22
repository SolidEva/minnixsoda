//! XDG-based runtime/persistent layout (ADR-0007/0008). All state is per-user;
//! nothing is written outside these directories.

use std::path::{Path, PathBuf};

/// `$XDG_RUNTIME_DIR/minnixsoda/` — the root that holds every VM's runtime dir.
/// Falls back to `/run/user/<uid>` semantics via `$XDG_RUNTIME_DIR`, then `/tmp`.
pub fn runtime_root() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("minnixsoda")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/` — control.sock, pid, console/chv/passt socks.
pub fn runtime_dir(vm: &str) -> PathBuf {
    runtime_root().join(vm)
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/ssh.endpoint` — the live `host:port` the SSH
/// forward listens on (ADR-0011). Written by the supervisor once the
/// host-loopback listener is bound; read by `soda ssh`/`sync`.
pub fn ssh_endpoint_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("ssh.endpoint")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/control.sock` — the control + event socket
/// the supervisor exposes (ADR-0007).
pub fn control_sock_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("control.sock")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/pid` — the host-side supervisor process pid
/// (ADR-0007 layout). Written while the VM is running; removed by clean
/// teardown and stale sweeps.
pub fn pid_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("pid")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/passt.sock` — passt vhost-user socket (the
/// netns child binds it).
pub fn passt_sock_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("passt.sock")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/chv-api.sock` — cloud-hypervisor API socket
/// (short name stays under SUN_LEN; used for the clean ACPI power-off).
pub fn chv_api_sock_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("chv-api.sock")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/console.log` — guest serial console.
pub fn console_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("console.log")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/supervisor.log` — the detached supervisor's
/// stdout/stderr when started in the background (ADR-0007: "detached/background
/// start by default"). Recreated fresh each boot after the runtime dir is wiped;
/// the launcher tails it to surface a start failure.
pub fn supervisor_log_path(vm: &str) -> PathBuf {
    runtime_dir(vm).join("supervisor.log")
}

/// `$XDG_RUNTIME_DIR/minnixsoda/<vm>/config.img` — the read-only guest config disk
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

/// `$XDG_DATA_HOME/minnixsoda/` — the root that holds every VM's data dir.
/// Falls back to `$HOME/.local/share`.
pub fn data_root() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("minnixsoda")
}

/// `$XDG_DATA_HOME/minnixsoda/<vm>/` — data.img, policy.toml, meta.toml.
pub fn data_dir(vm: &str) -> PathBuf {
    data_root().join(vm)
}

/// `$XDG_DATA_HOME/minnixsoda/<vm>/events.log` — the persisted event stream for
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

/// `$XDG_CONFIG_HOME/minnixsoda/` — user-owned config. Falls back to `$HOME/.config`.
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("minnixsoda")
}

/// `$XDG_CONFIG_HOME/minnixsoda/guests/` — one `<vm>/` dir per VM. Guests live
/// in their own subtree, so every other top-level config dir (`shared/`,
/// `profiles/`, `providers/`, `dotfiles/`) is just a neighbor of `guests/`, not
/// a peer of any VM — no VM name can collide with one.
pub fn guests_root() -> PathBuf {
    config_dir().join("guests")
}

/// `$XDG_CONFIG_HOME/minnixsoda/profiles/` — vendor and user policy profiles
/// (ADR-0015), one `<name>.toml` each.
pub fn profiles_dir() -> PathBuf {
    config_dir().join("profiles")
}

/// `$XDG_CONFIG_HOME/minnixsoda/profiles/<name>.toml`. `name` must already have
/// passed [`crate::profile::validate_name`].
pub fn profile_path(name: &str) -> PathBuf {
    profiles_dir().join(format!("{name}.toml"))
}

/// `$XDG_CONFIG_HOME/minnixsoda/providers/` — the user's own inference providers
/// (ADR-0020), one `<name>.toml` each. Host-wide; never copied into a VM.
/// A VM created with `soda create` resolves its providers from here (and
/// from nowhere else); a VM declared in the host config resolves from
/// [`system_providers_dir`] instead ([`crate::provider::Provenance`]).
pub fn providers_dir() -> PathBuf {
    config_dir().join("providers")
}

/// `$XDG_CONFIG_HOME/minnixsoda/providers/<name>.toml`. `name` must already have
/// passed [`crate::provider::validate_name`].
pub fn provider_path(name: &str) -> PathBuf {
    providers_dir().join(format!("{name}.toml"))
}

/// `<system_root>/providers/` — providers declared in the host config
/// (ADR-0022), one `<name>.toml` each, rendered read-only by the NixOS module
/// next to the VM definitions. Host config, not state: minnixsoda never writes
/// here. A VM declared in the host config resolves its providers from here
/// and, for now, from nowhere else.
pub fn system_providers_dir() -> PathBuf {
    system_root().join("providers")
}

/// `<system_root>/providers/<name>.toml`. `name` must already have passed
/// [`crate::provider::validate_name`].
pub fn system_provider_path(name: &str) -> PathBuf {
    system_providers_dir().join(format!("{name}.toml"))
}

/// `$XDG_DATA_HOME/minnixsoda/<vm>/quota.jsonl` — the VM's token quota ledger
/// (ADR-0020). In the data dir, out of the guest's reach.
pub fn quota_ledger_path(vm: &str) -> PathBuf {
    data_dir(vm).join("quota.jsonl")
}

/// `$XDG_CONFIG_HOME/minnixsoda/dotfiles/` — dotfile collections (ADR-0019), one
/// folder each.
pub fn dotfiles_dir() -> PathBuf {
    config_dir().join("dotfiles")
}

/// `$XDG_DATA_HOME/minnixsoda/<vm>/dotfiles/` — the VM's own copy of its merged
/// collections, written at `create` and shipped on the config disk (ADR-0019).
pub fn vm_dotfiles_dir(vm: &str) -> PathBuf {
    data_dir(vm).join("dotfiles")
}

/// The shared, editable guest input (ADR-0012): `configuration.nix` + `npins/`.
pub fn shared_guest_dir() -> PathBuf {
    config_dir().join("shared")
}

/// `$XDG_CONFIG_HOME/minnixsoda/guests/<vm>/` — the VM's user-owned config: its
/// guest input, which shadows the shared default.
pub fn vm_config_dir(vm: &str) -> PathBuf {
    guests_root().join(vm)
}

/// The guest input dir minnixsoda builds for `vm`: the generated `guest/` of a VM
/// declared in the host config (ADR-0022), else the VM's own if it has a
/// `configuration.nix`, else the shared default (ADR-0012).
pub fn resolve_guest_dir(vm: &str) -> PathBuf {
    resolve_guest_dir_with(&system_root(), vm)
}

/// [`resolve_guest_dir`] against an explicit definitions root (hermetic;
/// used by tests and the NixOS test fixture).
///
/// A declared VM's rendered `guest/` input wins outright: the host config is
/// authoritative for what runs inside (ADR-0022), so the user's
/// `guests/<vm>/` and `shared/` are not consulted for it — hand-editing a
/// declared VM's guest is not a thing. Want to hand-edit a guest? Don't
/// declare that VM.
///
/// Like the per-VM case, the check keys on the rendered input
/// (`guest/configuration.nix`), not on `definition.toml`: the module renders
/// both side by side, so a declared VM always resolves from the definition.
pub fn resolve_guest_dir_with(system_root: &Path, vm: &str) -> PathBuf {
    let defined = system_root.join("vms").join(vm).join("guest");
    if defined.join("configuration.nix").is_file() {
        return defined;
    }
    let over = vm_config_dir(vm);
    if over.join("configuration.nix").is_file() {
        over
    } else {
        shared_guest_dir()
    }
}

/// Environment override for the definitions root (ADR-0022), like the other
/// `MINNIXSODA_*` knobs. This is also how the NixOS test points the CLI at a
/// fixture instead of the host's `/etc`.
const SYSTEM_DIR_ENV: &str = "MINNIXSODA_SYSTEM_DIR";

/// `/etc/minnixsoda` — the **definitions root** (ADR-0022): what the NixOS host
/// module renders, symlinked from the host store by `environment.etc`, so a
/// switch is atomic and everything under it is read-only. Host config, not
/// state: minnixsoda never writes here.
pub fn system_root() -> PathBuf {
    std::env::var_os(SYSTEM_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/minnixsoda"))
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

/// Tests that touch `MINNIXSODA_SYSTEM_DIR`/`XDG_CONFIG_HOME` take this lock:
/// they mutate process-global state, and the tests in this binary run in
/// parallel. `pub(crate)` — [`crate::provider`]'s tests share it.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Point `XDG_CONFIG_HOME` at `config` until dropped, restoring whatever was
/// set before. Only take while holding [`ENV_LOCK`].
#[cfg(test)]
pub(crate) struct ConfigHomeGuard(Option<std::ffi::OsString>);
/// Point `MINNIXSODA_SYSTEM_DIR` (the definitions root, ADR-0022) at `dir`
/// until dropped. Only take while holding [`ENV_LOCK`].
#[cfg(test)]
pub(crate) struct SystemDirGuard(Option<std::ffi::OsString>);

#[cfg(test)]
impl SystemDirGuard {
    pub(crate) fn set(dir: &Path) -> SystemDirGuard {
        let guard = SystemDirGuard(std::env::var_os("MINNIXSODA_SYSTEM_DIR"));
        std::env::set_var("MINNIXSODA_SYSTEM_DIR", dir);
        guard
    }
}

#[cfg(test)]
impl Drop for SystemDirGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => std::env::set_var("MINNIXSODA_SYSTEM_DIR", v),
            None => std::env::remove_var("MINNIXSODA_SYSTEM_DIR"),
        }
    }
}

#[cfg(test)]
impl ConfigHomeGuard {
    pub(crate) fn set(config: &Path) -> ConfigHomeGuard {
        let guard = ConfigHomeGuard(std::env::var_os("XDG_CONFIG_HOME"));
        std::env::set_var("XDG_CONFIG_HOME", config);
        guard
    }
}

/// Point `XDG_DATA_HOME` at `data` until dropped, restoring whatever was set
/// before. Only take while holding [`ENV_LOCK`].
#[cfg(test)]
pub(crate) struct DataHomeGuard(Option<std::ffi::OsString>);

#[cfg(test)]
impl DataHomeGuard {
    pub(crate) fn set(data: &Path) -> DataHomeGuard {
        let guard = DataHomeGuard(std::env::var_os("XDG_DATA_HOME"));
        std::env::set_var("XDG_DATA_HOME", data);
        guard
    }
}

#[cfg(test)]
impl Drop for DataHomeGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => std::env::set_var("XDG_DATA_HOME", v),
            None => std::env::remove_var("XDG_DATA_HOME"),
        }
    }
}

#[cfg(test)]
impl Drop for ConfigHomeGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A runtime-dir name unique to this test process; `minnixsoda <pid>` dirs are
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

    #[test]
    fn system_root_defaults_to_etc_minnixsoda() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(SYSTEM_DIR_ENV);
        assert_eq!(system_root(), PathBuf::from("/etc/minnixsoda"));
    }

    #[test]
    fn vm_definition_dir_lives_under_the_definitions_root() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(SYSTEM_DIR_ENV);
        let vms = vm_definitions_root();
        assert_eq!(vms, PathBuf::from("/etc/minnixsoda/vms"));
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

    /// Scratch base for the guest-resolution tests: `<base>/defs/` is passed
    /// to [`resolve_guest_dir_with`] as the definitions root, `<base>/config/`
    /// is what [`ConfigHomeGuard`] points `XDG_CONFIG_HOME` at. Callers must
    /// hold `ENV_LOCK` — the guard mutates process-global env.
    fn guest_fixture(tag: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("minnixsoda-guests-{tag}-{}", std::process::id()));
        let _ = remove_dir_quiet(&base);
        std::fs::create_dir_all(base.join("defs")).unwrap();
        std::fs::create_dir_all(base.join("config")).unwrap();
        base
    }

    /// Lay down a guest input (`configuration.nix`) at `dir`.
    fn write_guest_input(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("configuration.nix"), "# guest input\n").unwrap();
    }

    #[test]
    fn a_declared_vms_guest_input_wins_over_user_layers() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = guest_fixture("defined");
        let _env = ConfigHomeGuard::set(&base.join("config"));
        // All three layers exist; only the definition's generated guest/ is
        // consulted (ADR-0022: the host config is authoritative for what runs
        // inside — neither `guests/<vm>/` nor `shared/` shadows it).
        let defined = base.join("defs/vms/agent/guest");
        write_guest_input(&defined);
        write_guest_input(&base.join("config/minnixsoda/guests/agent"));
        write_guest_input(&base.join("config/minnixsoda/shared"));
        assert_eq!(resolve_guest_dir_with(&base.join("defs"), "agent"), defined);
        let _ = remove_dir_quiet(&base);
    }

    #[test]
    fn the_vm_layer_wins_over_shared_when_not_declared() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = guest_fixture("vm-layer");
        let _env = ConfigHomeGuard::set(&base.join("config"));
        // An empty definitions root: nothing is declared, so ADR-0012's rule
        // stands unchanged — the VM's own layer beats the shared default.
        let own = base.join("config/minnixsoda/guests/agent");
        write_guest_input(&own);
        write_guest_input(&base.join("config/minnixsoda/shared"));
        assert_eq!(resolve_guest_dir_with(&base.join("defs"), "agent"), own);
        let _ = remove_dir_quiet(&base);
    }

    #[test]
    fn shared_is_the_fallback_when_the_vm_has_no_layer() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = guest_fixture("shared");
        let _env = ConfigHomeGuard::set(&base.join("config"));
        let shared = base.join("config/minnixsoda/shared");
        write_guest_input(&shared);
        assert_eq!(resolve_guest_dir_with(&base.join("defs"), "agent"), shared);
        let _ = remove_dir_quiet(&base);
    }

    #[test]
    fn resolution_keys_on_the_rendered_guest_input() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = guest_fixture("no-guest");
        let _env = ConfigHomeGuard::set(&base.join("config"));
        // A definition dir without its rendered `guest/` is a broken render
        // the module never produces (the chunk-8 render test asserts all
        // three files land together); resolution keys on the rendered input
        // — like the per-VM case keys on `configuration.nix` — so this falls
        // back to the user layers rather than returning a dir with nothing
        // to build.
        let defs = base.join("defs");
        std::fs::create_dir_all(defs.join("vms/agent")).unwrap();
        std::fs::write(defs.join("vms/agent/definition.toml"), "# broken render\n").unwrap();
        let own = base.join("config/minnixsoda/guests/agent");
        write_guest_input(&own);
        assert_eq!(resolve_guest_dir_with(&defs, "agent"), own);
        let _ = remove_dir_quiet(&base);
    }

    #[test]
    fn resolve_guest_dir_reads_the_definitions_root_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = guest_fixture("env");
        let _env = ConfigHomeGuard::set(&base.join("config"));
        std::env::set_var(SYSTEM_DIR_ENV, base.join("defs"));
        // No user layer exists at all — the only guest input is the
        // definition's, so the path the public wrapper returns proves the
        // env knob (chunk 1) flows through to guest resolution.
        let defined = base.join("defs/vms/agent/guest");
        write_guest_input(&defined);
        assert_eq!(resolve_guest_dir("agent"), defined);
        std::env::remove_var(SYSTEM_DIR_ENV);
        let _ = remove_dir_quiet(&base);
    }
}
