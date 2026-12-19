//! Read-only VM definitions, rendered by the NixOS host module (ADR-0022).
//!
//! A declared VM's immutable inputs live under the definitions root
//! ([`crate::paths::system_root`], `/etc/sodabox` by default):
//! `vms/<name>/definition.toml` holds its shape, and the generated `guest/`
//! input sits next to it. The module renders both from the host
//! configuration; they are store paths symlinked into `/etc`, read-only by
//! construction, and sodabox never writes there. This module is the reading
//! side — [`VmDefinition`] is the file contract the NixOS module renders
//! to, so its serialization is pinned by tests.
//!
//! Definition = immutable inputs only. The mutable parts of a VM — the SSH
//! port assignment, creation time, disks, policy overlay, quota ledger —
//! stay in the running user's data dir (ADR-0011 keeps the port in state
//! precisely so it is stable across restarts and unique across VMs), which
//! is why none of them appear here.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::storage;
use crate::vm::{Persist, DEFAULT_HOME_DISK};

/// Contents of `<definitions root>/vms/<vm>/definition.toml` — the shape of
/// a VM declared in the host config (ADR-0022). The same vocabulary `soda
/// create` records in `meta.toml`, plus the `user` the VM belongs to: a
/// declared VM shows up for that user and its state lives in their data dir.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmDefinition {
    /// The VM's name. Must match the directory the definition is rendered
    /// under; [`VmDefinition::load_in`] checks that.
    pub name: String,
    /// The unprivileged user the VM belongs to and runs as. Required by the
    /// module (ADR-0022: it does not manage users — this one must exist).
    pub user: String,
    /// Guest vCPUs.
    pub cpus: u32,
    /// Guest RAM, in the CLI's size vocabulary rendered as-is (e.g.
    /// `"2048M"`, `"4G"`), parsed via [`storage::parse_mem_mib`] like
    /// `create --mem`.
    pub mem: String,
    /// Data disk size (sparse, ADR-0008), parsed via [`storage::parse_size`]
    /// like `create --disk`.
    pub disk: String,
    /// Home disk size. Serialized as `homeDisk` — the ADR spells the
    /// definition's keys in camelCase, a deliberate difference from
    /// `meta.toml`'s `home_disk`. Unset means [`DEFAULT_HOME_DISK`].
    #[serde(rename = "homeDisk", default, skip_serializing_if = "Option::is_none")]
    pub home_disk: Option<String>,
    /// What survives a stop (ADR-0014), the same vocabulary as
    /// `create --persist`.
    pub persist: Persist,
}

impl VmDefinition {
    /// The home disk size (`home.img`), defaulting like `create --home-disk`.
    pub fn home_disk(&self) -> &str {
        self.home_disk.as_deref().unwrap_or(DEFAULT_HOME_DISK)
    }

    /// Check the definition with the same rules `soda create` applies to its
    /// flags, so a bad render fails loudly at load instead of at first boot.
    /// A definition is machine-rendered host config, not user state: a
    /// validation failure means the module and the CLI disagree, which is
    /// exactly the drift ADR-0022 wants surfaced.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("name must not be empty".to_string());
        }
        if self.user.is_empty() {
            return Err("user must not be empty".to_string());
        }
        storage::parse_mem_mib(&self.mem).map_err(|e| format!("mem: {e}"))?;
        storage::parse_size(&self.disk).map_err(|e| format!("disk: {e}"))?;
        if let Some(h) = &self.home_disk {
            storage::parse_size(h).map_err(|e| format!("homeDisk: {e}"))?;
        }
        Ok(())
    }

    /// `<definitions root>/vms/<vm>/definition.toml`.
    pub fn path(vm: &str) -> PathBuf {
        paths::vm_definition_dir(vm).join("definition.toml")
    }

    /// `<definitions root>/vms/<vm>/policy.toml` — the base policy the NixOS
    /// module renders next to the definition (ADR-0022): the *whole* policy
    /// of a declared VM for now — the data-dir file is not consulted — and
    /// read-only like everything under the definitions root.
    pub fn policy_path(vm: &str) -> PathBuf {
        paths::vm_definition_dir(vm).join("policy.toml")
    }

    /// Load `definition.toml` for `vm` from the definitions root. A missing
    /// definition is `NotFound` — the VM is simply not declared. Anything
    /// unparseable or invalid is `InvalidData` naming the file: never skip a
    /// broken definition silently.
    pub fn load(vm: &str) -> io::Result<VmDefinition> {
        Self::load_in(&paths::vm_definitions_root(), vm)
    }

    /// [`VmDefinition::load`] against an explicit `vms/` root (hermetic;
    /// used by tests and the NixOS test fixture).
    pub fn load_in(vms: &Path, vm: &str) -> io::Result<VmDefinition> {
        let path = vms.join(vm).join("definition.toml");
        let text = std::fs::read_to_string(&path)?;
        let def: VmDefinition = toml::from_str(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })?;
        if def.name != vm {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: defines VM '{}' but is rendered under '{vm}'",
                    path.display(),
                    def.name
                ),
            ));
        }
        def.validate().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        })?;
        Ok(def)
    }

    /// The definition of `vm` if the name is declared in the host config
    /// (ADR-0022), `Ok(None)` if it is not — the guard behind the CLI's
    /// lifecycle edges: `create` refuses a declared name, `rm` says what
    /// remains. A definition that exists but does not load comes back as
    /// `Err` rather than `Ok(None)`: the name is host-owned either way, so a
    /// broken render must not silently become a creatable name.
    pub fn declared(vm: &str) -> io::Result<Option<VmDefinition>> {
        Self::declared_in(&paths::vm_definitions_root(), vm)
    }

    /// [`VmDefinition::declared`] against an explicit `vms/` root (hermetic;
    /// used by tests).
    pub fn declared_in(vms: &Path, vm: &str) -> io::Result<Option<VmDefinition>> {
        match Self::load_in(vms, vm) {
            Ok(def) => Ok(Some(def)),
            // A missing definition is the common case on every non-NixOS
            // host: the name is simply not declared.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Enumerate the declared VMs, sorted by name (ADR-0022: `soda ls`
    /// merges these with the data root). A directory is a declared VM iff
    /// its `definition.toml` loads; anything else is skipped, mirroring
    /// [`crate::vm::VmMeta::list_in`]. A missing root means nothing is
    /// declared — the case on every non-NixOS host.
    pub fn list() -> io::Result<Vec<VmDefinition>> {
        Self::list_in(&paths::vm_definitions_root())
    }

    /// [`VmDefinition::list`] against an explicit `vms/` root (hermetic;
    /// used by tests).
    pub fn list_in(vms: &Path) -> io::Result<Vec<VmDefinition>> {
        let entries = match std::fs::read_dir(vms) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // A non-UTF-8 name cannot match any VM the CLI can address.
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // Same strictness as `load_in`: a definition that does not parse
            // and validate is skipped here, but `load` still surfaces it.
            if let Ok(def) = Self::load_in(vms, &name) {
                out.push(def);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh `vms/` root per test, like `vm.rs`'s `scratch_dir`.
    fn scratch_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sodabox-defs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Render `text` as `<vms>/<vm>/definition.toml`.
    fn write_definition(vms: &Path, vm: &str, text: &str) {
        let dir = vms.join(vm);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("definition.toml"), text).unwrap();
    }

    /// The ADR-0022 example VM, as the module renders it.
    fn sample(vm: &str) -> String {
        format!(
            "name = \"{vm}\"\nuser = \"eva\"\ncpus = 12\nmem = \"4G\"\ndisk = \"8G\"\n\
             homeDisk = \"1G\"\npersist = \"home\"\n"
        )
    }

    #[test]
    fn roundtrip_pins_the_file_contract() {
        let def = VmDefinition {
            name: "agent".to_string(),
            user: "eva".to_string(),
            cpus: 12,
            mem: "4G".to_string(),
            disk: "8G".to_string(),
            home_disk: Some("1G".to_string()),
            persist: Persist::Home,
        };
        let text = toml::to_string(&def).unwrap();
        // The keys the NixOS module must render (chunk 8 builds against
        // this), including the ADR's camelCase `homeDisk`.
        assert!(text.contains("homeDisk = \"1G\""), "{text}");
        assert!(text.contains("persist = \"home\""), "{text}");
        assert_eq!(toml::from_str::<VmDefinition>(&text).unwrap(), def);
    }

    #[test]
    fn load_reads_a_rendered_definition() {
        let root = scratch_root("load");
        write_definition(&root, "agent", &sample("agent"));
        let def = VmDefinition::load_in(&root, "agent").unwrap();
        assert_eq!(def.name, "agent");
        assert_eq!(def.user, "eva");
        assert_eq!(def.cpus, 12);
        assert_eq!(def.mem, "4G");
        assert_eq!(def.disk, "8G");
        assert_eq!(def.home_disk(), "1G");
        assert_eq!(def.persist, Persist::Home);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn home_disk_defaults_when_unset() {
        let root = scratch_root("default-home");
        let text = sample("agent").replace("homeDisk = \"1G\"\n", "");
        write_definition(&root, "agent", &text);
        let def = VmDefinition::load_in(&root, "agent").unwrap();
        assert_eq!(def.home_disk, None);
        assert_eq!(def.home_disk(), DEFAULT_HOME_DISK);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_rejects_invalid_sizes_like_create() {
        let root = scratch_root("bad-sizes");
        // The same values `create` rejects up front, per ADR-0022.
        for (field, good, bad) in [
            ("disk", "8G", "banana"),
            ("mem", "4G", "0"),
            ("homeDisk", "1G", "12Z"),
        ] {
            let text = sample("agent").replace(
                &format!("{field} = \"{good}\""),
                &format!("{field} = \"{bad}\""),
            );
            write_definition(&root, "agent", &text);
            let err = VmDefinition::load_in(&root, "agent").unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "{field} = {bad}: {err}"
            );
            assert!(err.to_string().contains("definition.toml"), "{err}");
            let _ = std::fs::remove_file(root.join("agent").join("definition.toml"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_rejects_a_name_mismatch() {
        let root = scratch_root("mismatch");
        write_definition(&root, "agent", &sample("other"));
        let err = VmDefinition::load_in(&root, "agent").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("'other'"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_rejects_an_empty_user() {
        let root = scratch_root("no-user");
        write_definition(
            &root,
            "agent",
            &sample("agent").replace("user = \"eva\"", "user = \"\""),
        );
        assert_eq!(
            VmDefinition::load_in(&root, "agent").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_missing_is_not_found() {
        let root = scratch_root("missing");
        assert_eq!(
            VmDefinition::load_in(&root, "agent").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_scans_sorts_and_skips() {
        let root = scratch_root("list");
        write_definition(&root, "beta", &sample("beta"));
        write_definition(&root, "alpha", &sample("alpha"));
        // A directory without a definition is not a declared VM…
        std::fs::create_dir_all(root.join("not-a-vm")).unwrap();
        // …and one whose definition does not validate is skipped here
        // (load still surfaces it loudly).
        write_definition(
            &root,
            "broken",
            &sample("broken").replace("disk = \"8G\"", "disk = \"8X\""),
        );
        let names: Vec<String> = VmDefinition::list_in(&root)
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["alpha".to_string(), "beta".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_on_a_missing_root_is_empty() {
        assert!(VmDefinition::list_in(&scratch_root("empty").join("nope"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn declared_distinguishes_missing_from_declared_and_broken() {
        let root = scratch_root("declared");
        // Not declared — the common case: `create` proceeds, `rm` removes.
        assert_eq!(VmDefinition::declared_in(&root, "agent").unwrap(), None);
        write_definition(&root, "agent", &sample("agent"));
        // Declared — `create` refuses the name, `rm` says what remains.
        let def = VmDefinition::declared_in(&root, "agent").unwrap().unwrap();
        assert_eq!((def.name.as_str(), def.user.as_str()), ("agent", "eva"));
        // A definition that exists but does not load is `Err`, not `None`:
        // the name is host-owned all the same, so a broken render can never
        // silently become a creatable name.
        write_definition(
            &root,
            "broken",
            &sample("broken").replace("disk = \"8G\"", "disk = \"8X\""),
        );
        let err = VmDefinition::declared_in(&root, "broken").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("definition.toml"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
