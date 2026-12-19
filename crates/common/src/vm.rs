//! Per-VM metadata (`meta.toml`), written by `soda create` and read by
//! `start`/`ls` (ADR-0007/0008). Human-editable TOML, one file per VM.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::definition::VmDefinition;
use crate::{paths, ssh, storage};

/// Default size of a VM's home disk (`home.img`). Sparse, so it costs only what
/// the home actually holds.
pub const DEFAULT_HOME_DISK: &str = "1G";

/// What a VM keeps across a stop (ADR-0014).
///
/// Every VM has the same two read-write disks, so the guest layout never
/// depends on the mode: `data.img` (`/persistent`: writable store, work tree)
/// and `home.img` (`/persistent/home`: `/root` and the sshd host key). The mode
/// only decides which of them are **scratch** — a fresh sparse file made at
/// every start and deleted at stop — rather than kept. The guest always runs on
/// disk, never on a RAM disk; but a stopped VM costs no space for its scratch
/// disks, so the combined `--disk` sizes of all VMs may exceed the free space
/// as long as only some of them run at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Persist {
    /// Both disks are kept: home, writable store and work tree all survive
    /// (ADR-0008).
    #[default]
    Full,
    /// Only the home disk is kept — `/root` (tool config) and sodabox's own
    /// guest state (the sshd host key); `data.img` is scratch.
    Home,
    /// Nothing guest-side survives: both disks are scratch. The sshd host key is
    /// held by the host instead (see [`ssh::pinned_guest_host_key`]).
    None,
}

impl Persist {
    pub fn as_str(self) -> &'static str {
        match self {
            Persist::Full => "full",
            Persist::Home => "home",
            Persist::None => "none",
        }
    }

    /// Whether `data.img` is scratch (recreated each start, deleted at stop).
    pub fn scratch_data(self) -> bool {
        self != Persist::Full
    }

    /// Whether `home.img` is scratch (recreated each start, deleted at stop).
    pub fn scratch_home(self) -> bool {
        self == Persist::None
    }
}

impl fmt::Display for Persist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_str())
    }
}

impl FromStr for Persist {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "full" => Ok(Persist::Full),
            "home" => Ok(Persist::Home),
            "none" => Ok(Persist::None),
            other => Err(format!(
                "unknown persist mode '{other}' (expected full, home or none)"
            )),
        }
    }
}

/// The read-write disks of one launch, from [`VmMeta::prepare_disks`]. Either
/// both are present or neither (a diskless debug boot), so the guest device
/// names are fixed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchDisks {
    /// `data.img`, mounted at `/persistent` (→ `/dev/vdc`).
    pub data: Option<PathBuf>,
    /// `home.img`, mounted at `/persistent/home` (→ `/dev/vdd`).
    pub home: Option<PathBuf>,
}

/// Contents of `<data-dir>/<vm>/meta.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmMeta {
    pub name: String,
    pub cpus: u32,
    /// Guest RAM, human size (e.g. `"2048M"`), parsed via `storage::parse_size`.
    pub mem: String,
    /// Data disk size, human size (e.g. `"8G"`).
    pub disk: String,
    /// Host-loopback port of this VM's SSH forward (ADR-0011), assigned
    /// at `create` and then **owned by this VM for its lifetime**. Keeping the
    /// assignment in state is what makes the port stable across restarts and
    /// unique across VMs — nothing is derived or probed per boot.
    pub ssh_port: u16,
    /// What survives a stop (ADR-0014).
    pub persist: Persist,
    /// Size of the home disk (`home.img`, `/persistent/home`); unset means
    /// [`DEFAULT_HOME_DISK`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_disk: Option<String>,
    /// The dotfile collections merged at `create`, in order (ADR-0019). A record
    /// only: the VM's `dotfiles/` copy is what it gets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dotfiles: Vec<String>,
    /// Unix seconds at creation.
    pub created: u64,
}

impl VmMeta {
    /// The home disk size (`home.img`).
    pub fn home_disk(&self) -> &str {
        self.home_disk.as_deref().unwrap_or(DEFAULT_HOME_DISK)
    }

    /// Get both read-write disks ready for a launch (ADR-0014). Call with the
    /// data-disk lock held (`storage::DataImgLock`), since this deletes and
    /// recreates scratch disks.
    ///
    /// A kept disk is used as is (created blank if missing); a scratch disk is
    /// always replaced by a blank one — which also reclaims a scratch disk left
    /// behind by a crashed supervisor. The guest formats blank disks on boot.
    ///
    /// The one exception: a `full` VM whose `data.img` is gone boots diskless,
    /// as before, rather than silently starting over on an empty disk.
    pub fn prepare_disks(&self) -> io::Result<LaunchDisks> {
        self.prepare_disks_in(&paths::data_dir(&self.name))
    }

    /// [`VmMeta::prepare_disks`] against an explicit data dir (hermetic; tests).
    pub fn prepare_disks_in(&self, dir: &Path) -> io::Result<LaunchDisks> {
        let data = dir.join(storage::DATA_IMG);
        let home = dir.join(storage::HOME_IMG);
        if !self.persist.scratch_data() && !data.exists() {
            return Ok(LaunchDisks::default());
        }
        prepare_disk(&data, &self.disk, self.persist.scratch_data())?;
        prepare_disk(&home, self.home_disk(), self.persist.scratch_home())?;
        Ok(LaunchDisks {
            data: Some(data),
            home: Some(home),
        })
    }

    /// Delete the scratch disks after the VM has exited (ADR-0014), freeing
    /// their host space. Kept disks are never touched.
    pub fn discard_scratch(&self) -> io::Result<()> {
        self.discard_scratch_in(&paths::data_dir(&self.name))
    }

    /// [`VmMeta::discard_scratch`] against an explicit data dir (tests).
    pub fn discard_scratch_in(&self, dir: &Path) -> io::Result<()> {
        if self.persist.scratch_data() {
            remove_if_present(&dir.join(storage::DATA_IMG))?;
        }
        if self.persist.scratch_home() {
            remove_if_present(&dir.join(storage::HOME_IMG))?;
        }
        Ok(())
    }

    pub fn path(vm: &str) -> PathBuf {
        paths::data_dir(vm).join("meta.toml")
    }

    /// Load `meta.toml` for `vm`. A missing file surfaces as `NotFound`.
    pub fn load(vm: &str) -> io::Result<VmMeta> {
        let text = std::fs::read_to_string(Self::path(vm))?;
        toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// [`VmMeta::load`] against an explicit data root (hermetic; used by
    /// [`VmMeta::ensure_for_definition_in`] and tests).
    pub fn load_in(root: &Path, vm: &str) -> io::Result<VmMeta> {
        let text = std::fs::read_to_string(root.join(vm).join("meta.toml"))?;
        toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Enumerate all VMs under the data root (`soda ls`), sorted by name. A
    /// directory is a VM iff it holds a readable `meta.toml`; anything else is
    /// skipped. A missing data root just means no VMs yet.
    pub fn list() -> io::Result<Vec<VmMeta>> {
        Self::list_in(&paths::data_root())
    }

    /// [`VmMeta::list`] against an explicit data root (hermetic; used by tests).
    pub fn list_in(root: &Path) -> io::Result<Vec<VmMeta>> {
        let entries = match std::fs::read_dir(root) {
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
            let meta = entry.path().join("meta.toml");
            if let Ok(text) = std::fs::read_to_string(&meta) {
                if let Ok(m) = toml::from_str::<VmMeta>(&text) {
                    out.push(m);
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Pick an SSH forward port for VM `name`, avoiding everything in `taken`,
    /// with a message that says what the range is when it is full. Allocation
    /// is the lowest port in the range no *other* VM is assigned (see
    /// [`VmMeta::ssh_ports_taken`]), so it never collides with a VM that happens
    /// to be stopped. Does **not** persist — the caller saves, which is what
    /// makes the assignment durable.
    pub fn allocate_ssh_port(name: &str, taken: &[u16]) -> io::Result<u16> {
        crate::ssh::allocate_port(taken, ssh::HOST_SSH_BASE_PORT, ssh::HOST_SSH_PORTS).ok_or_else(
            || {
                io::Error::other(format!(
                    "no free host SSH port for '{}' in {}..{} — {} already taken; \
                     remove an unused VM (`soda rm`) to free one",
                    name,
                    ssh::HOST_SSH_BASE_PORT,
                    ssh::HOST_SSH_BASE_PORT + ssh::HOST_SSH_PORTS - 1,
                    taken.len(),
                ))
            },
        )
    }

    /// The SSH ports every VM *except* `except` has assigned — the allocator's
    /// state, read straight from the on-disk metadata.
    pub fn ssh_ports_taken(except: &str) -> io::Result<Vec<u16>> {
        Self::ssh_ports_taken_in(&paths::data_root(), except)
    }

    /// [`VmMeta::ssh_ports_taken`] against an explicit data root (hermetic; tests).
    pub fn ssh_ports_taken_in(root: &Path, except: &str) -> io::Result<Vec<u16>> {
        Ok(Self::list_in(root)?
            .into_iter()
            .filter(|m| m.name != except)
            .map(|m| m.ssh_port)
            .collect())
    }

    /// Serialize to the VM's `meta.toml` (creating the data dir if needed).
    pub fn save(&self) -> io::Result<()> {
        self.save_in(&paths::data_root())
    }

    /// [`VmMeta::save`] into `<root>/<vm>/meta.toml` (hermetic; used by
    /// [`VmMeta::ensure_for_definition_in`] and tests).
    pub fn save_in(&self, root: &Path) -> io::Result<()> {
        let path = root.join(&self.name).join("meta.toml");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string(self).map_err(io::Error::other)?;
        std::fs::write(path, format!("# sodabox VM metadata\n{body}"))
    }

    /// The metadata `soda start` boots `vm` with (ADR-0022): a VM declared
    /// in the host config starts straight from its definition — no `create`
    /// step — so [`VmMeta::ensure_for_definition`] materializes its record
    /// on the first start and refreshes the shape on every start; a user
    /// VM's record is loaded from its data dir as before. A `NotFound` here
    /// means the VM is neither declared nor created.
    pub fn for_start(vm: &str) -> io::Result<VmMeta> {
        match VmDefinition::declared(vm)? {
            Some(def) => Self::ensure_for_definition(&def),
            None => Self::load(vm),
        }
    }

    /// The metadata to boot a declared VM with (ADR-0022): the definition is
    /// authoritative for the shape (cpus/mem/disk/homeDisk/persist — a
    /// host-config change applies at the next start), `meta.toml` is the
    /// record for what only the data dir can know: the SSH port assignment
    /// (ADR-0011 — state, so it is stable across restarts and unique across
    /// VMs) and the creation time.
    ///
    /// - **First start** (`meta.toml` absent): materialize the record
    ///   `create` would have written, allocating the port with the same
    ///   allocator, and provision the kept disks the same way (`create`'s
    ///   step 3, ADR-0014) — `prepare_disks` cannot stand in for that: it
    ///   *keeps* a `full` VM's `data.img`, and its missing-disk case is the
    ///   deliberate diskless boot of a user VM whose disk was deleted,
    ///   which must not become the shape of a declared VM's first boot.
    ///   No dotfiles — collections are not part of a definition.
    /// - **Re-start**: refresh the shape fields from the definition, keeping
    ///   port, `created` and `dotfiles`; the file is rewritten only when the
    ///   shape actually changed. Disks are not touched — an adopted VM (or a
    ///   declared VM after a disk was deleted) keeps today's semantics.
    ///
    /// Everything else in the data dir — disks, `policy.toml`, ledger,
    /// events — is not the definition's to touch, which is what makes
    /// adopting an existing user VM of the same name free (ADR-0022): it
    /// keeps its state whole and simply comes up with the declared shape.
    pub fn ensure_for_definition(def: &VmDefinition) -> io::Result<VmMeta> {
        Self::ensure_for_definition_in(def, &paths::data_root())
    }

    /// [`VmMeta::ensure_for_definition`] against an explicit data root
    /// (hermetic; used by tests).
    pub fn ensure_for_definition_in(def: &VmDefinition, root: &Path) -> io::Result<VmMeta> {
        match Self::load_in(root, &def.name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // The port stays in state per ADR-0011, so it is allocated
                // exactly once, here — never derived per boot.
                let taken = Self::ssh_ports_taken_in(root, &def.name)?;
                let ssh_port = Self::allocate_ssh_port(&def.name, &taken)?;
                let created = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let meta = Self::from_definition(def, ssh_port, created);
                meta.save_in(root)?;
                Self::provision_kept_disks_in(def, root)?;
                // The first start of an adopted user VM is the one moment its
                // old hand-built policy stops mattering (ADR-0022, for now):
                // say so instead of leaving a dead file to be mistaken for
                // the policy in force.
                let stale_policy = root.join(&def.name).join("policy.toml");
                if stale_policy.is_file() {
                    println!(
                        "note: {} exists but is not consulted for '{}' — a declared \
                         VM's policy comes from the host config (ADR-0022)",
                        stale_policy.display(),
                        def.name
                    );
                }
                Ok(meta)
            }
            Ok(mut meta) => {
                // The definition owns the shape; the record owns the rest.
                let before = meta.clone();
                meta.cpus = def.cpus;
                meta.mem = def.mem.clone();
                meta.disk = def.disk.clone();
                meta.home_disk = def.home_disk.clone();
                meta.persist = def.persist;
                if meta != before {
                    meta.save_in(root)?;
                }
                Ok(meta)
            }
            Err(e) => Err(e),
        }
    }

    /// The first-start record for `def`'s VM: the shape from the definition,
    /// the port from the allocator (ADR-0011), no dotfiles.
    fn from_definition(def: &VmDefinition, ssh_port: u16, created: u64) -> VmMeta {
        VmMeta {
            name: def.name.clone(),
            cpus: def.cpus,
            mem: def.mem.clone(),
            disk: def.disk.clone(),
            ssh_port,
            persist: def.persist,
            home_disk: def.home_disk.clone(),
            dotfiles: Vec::new(),
            created,
        }
    }

    /// Create the kept disks of `def`'s VM, blank and sparse, if absent —
    /// exactly the provisioning `soda create` performs (ADR-0014), so that a
    /// declared VM's first start — which *is* its `create` (ADR-0022) — lays
    /// down what its persistence mode keeps. Scratch disks are none of this
    /// function's business: `prepare_disks` makes them fresh at every boot
    /// and deletes them at stop.
    fn provision_kept_disks_in(def: &VmDefinition, root: &Path) -> io::Result<()> {
        let dir = root.join(&def.name);
        if !def.persist.scratch_data() {
            storage::ensure_sparse(&dir.join(storage::DATA_IMG), &def.disk)?;
        }
        if !def.persist.scratch_home() {
            storage::ensure_sparse(&dir.join(storage::HOME_IMG), def.home_disk())?;
        }
        Ok(())
    }
}

/// Provenance of a listed VM (ADR-0022): where its shape comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// Declared in the host config (`sodabox.vms.<name>`): the definition is
    /// authoritative for resources and the guest input.
    Declared,
    /// Created imperatively with `soda create`; its `meta.toml` is the whole
    /// truth.
    User,
}

/// One row of the merged VM listing ([`list_all`], ADR-0022): a VM the
/// current user can address, whether it is declared in the host config or
/// was created imperatively.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedVm {
    pub name: String,
    pub provenance: Provenance,
    /// Whether the VM has a data dir. For a declared VM that is exactly "has
    /// been started at least once" — state materializes on the first `start`
    /// — while a user VM gets one from `create`.
    pub has_state: bool,
    /// The shape: from the definition for a declared VM (the host config is
    /// authoritative, so a definition change shows here before the next
    /// start) or from `meta.toml` for a user VM.
    pub cpus: u32,
    pub mem: String,
    pub disk: String,
    pub persist: Persist,
}

impl ListedVm {
    pub fn source_label(&self) -> &'static str {
        match self.provenance {
            Provenance::User => "user",
            Provenance::Declared if self.has_state => "declared",
            Provenance::Declared => "declared-never-started",
        }
    }
}

/// The merged VM listing behind `soda ls` and completions (ADR-0022: `soda ls`
/// "merges the definitions root with the data root"): every VM the current
/// user can address.
pub fn list_all() -> io::Result<Vec<ListedVm>> {
    list_all_in(
        &paths::vm_definitions_root(),
        &paths::data_root(),
        std::env::var("USER").ok().as_deref(),
    )
}

/// [`list_all`] against explicit roots and an explicit current user
/// (hermetic; used by tests and the NixOS test fixture).
pub fn list_all_in(vms: &Path, data: &Path, user: Option<&str>) -> io::Result<Vec<ListedVm>> {
    let declared: Vec<_> = crate::definition::VmDefinition::list_in(vms)?
        .into_iter()
        .filter(|d| user == Some(d.user.as_str()))
        .collect();
    let metas = VmMeta::list_in(data)?;

    let mut out = Vec::new();
    for d in &declared {
        // A same-named data dir means the declared VM has been started at
        // least once (first start materializes it); the definition stays
        // authoritative for the shape either way.
        out.push(ListedVm {
            name: d.name.clone(),
            provenance: Provenance::Declared,
            has_state: metas.iter().any(|m| m.name == d.name),
            cpus: d.cpus,
            mem: d.mem.clone(),
            disk: d.disk.clone(),
            persist: d.persist,
        });
    }
    for m in &metas {
        // Only *this user's* declarations merge. A meta named like another
        // user's declared VM is this user's own VM (created before the name
        // was declared, say) and stays one.
        if declared.iter().any(|d| d.name == m.name) {
            continue;
        }
        out.push(ListedVm {
            name: m.name.clone(),
            provenance: Provenance::User,
            has_state: true,
            cpus: m.cpus,
            mem: m.mem.clone(),
            disk: m.disk.clone(),
            persist: m.persist,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// A disk of human `size` at `path`: replaced by a blank one if `scratch`,
/// otherwise kept (created blank only if missing).
fn prepare_disk(path: &Path, size: &str, scratch: bool) -> io::Result<()> {
    if !scratch {
        return storage::ensure_sparse(path, size).map(|_| ());
    }
    let bytes = storage::parse_size(size).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("size of {}: {e}", path.display()),
        )
    })?;
    storage::recreate_sparse(path, bytes).map(|_| ())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let m = VmMeta {
            name: "demo".into(),
            cpus: 2,
            mem: "2048M".into(),
            disk: "8G".into(),
            ssh_port: 3522,
            persist: Persist::Full,
            home_disk: None,
            dotfiles: Vec::new(),
            created: 1_700_000_000,
        };
        let text = toml::to_string(&m).unwrap();
        assert!(text.contains("ssh_port = 3522"));
        // An empty dotfiles list is left out of the file.
        assert!(!text.contains("dotfiles"));
        let back: VmMeta = toml::from_str(&text).unwrap();
        assert_eq!(back.name, "demo");
        assert_eq!(back.cpus, 2);
        assert_eq!(back.mem, "2048M");
        assert_eq!(back.disk, "8G");
        assert_eq!(back.created, 1_700_000_000);
    }

    fn write_vm(root: &Path, name: &str) {
        write_vm_port(root, name, ssh::HOST_SSH_BASE_PORT);
    }

    fn write_vm_port(root: &Path, name: &str, ssh_port: u16) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let m = VmMeta {
            name: name.into(),
            cpus: 1,
            mem: "512M".into(),
            disk: "1G".into(),
            ssh_port,
            persist: Persist::Full,
            home_disk: None,
            dotfiles: Vec::new(),
            created: 0,
        };
        std::fs::write(dir.join("meta.toml"), toml::to_string(&m).unwrap()).unwrap();
    }

    fn meta(name: &str, ssh_port: u16) -> VmMeta {
        VmMeta {
            name: name.into(),
            cpus: 1,
            mem: "512M".into(),
            disk: "1G".into(),
            ssh_port,
            persist: Persist::Full,
            home_disk: None,
            dotfiles: Vec::new(),
            created: 0,
        }
    }

    #[test]
    fn persist_roundtrips_through_toml_and_str() {
        for mode in [Persist::Full, Persist::Home, Persist::None] {
            let mut m = meta("demo", ssh::HOST_SSH_BASE_PORT);
            m.persist = mode;
            let text = toml::to_string(&m).unwrap();
            assert!(text.contains(&format!("persist = \"{mode}\"")), "{text}");
            let back: VmMeta = toml::from_str(&text).unwrap();
            assert_eq!(back.persist, mode);
            assert_eq!(mode.as_str().parse::<Persist>().unwrap(), mode);
        }
        assert!("ephemeral".parse::<Persist>().is_err());
        // Which disks are scratch, per mode.
        let scratch = |p: Persist| (p.scratch_data(), p.scratch_home());
        assert_eq!(scratch(Persist::Full), (false, false));
        assert_eq!(scratch(Persist::Home), (true, false));
        assert_eq!(scratch(Persist::None), (true, true));
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sodabox-disks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn full_mode_keeps_both_disks() {
        let dir = scratch_dir("full");
        let m = meta("demo", ssh::HOST_SSH_BASE_PORT);
        let (data, home) = (dir.join(storage::DATA_IMG), dir.join(storage::HOME_IMG));
        // No data.img: a diskless boot, nothing created behind the user's back.
        assert_eq!(m.prepare_disks_in(&dir).unwrap(), LaunchDisks::default());
        assert!(!data.exists() && !home.exists());

        // An existing data.img is the VM's state: attached unchanged, with its
        // home disk (made on first use), and neither is discarded at stop.
        std::fs::write(&data, b"state").unwrap();
        let d = m.prepare_disks_in(&dir).unwrap();
        assert_eq!(
            d,
            LaunchDisks {
                data: Some(data.clone()),
                home: Some(home.clone())
            }
        );
        std::fs::write(&home, b"config").unwrap();
        m.discard_scratch_in(&dir).unwrap();
        m.prepare_disks_in(&dir).unwrap();
        assert_eq!(std::fs::read(&data).unwrap(), b"state");
        assert_eq!(std::fs::read(&home).unwrap(), b"config");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn home_mode_recreates_data_and_keeps_home() {
        let dir = scratch_dir("home");
        let mut m = meta("demo", ssh::HOST_SSH_BASE_PORT);
        m.persist = Persist::Home;
        m.disk = "16M".into();
        m.home_disk = Some("4M".into());
        let (data, home) = (dir.join(storage::DATA_IMG), dir.join(storage::HOME_IMG));

        let d = m.prepare_disks_in(&dir).unwrap();
        assert_eq!(
            d,
            LaunchDisks {
                data: Some(data.clone()),
                home: Some(home.clone())
            }
        );
        assert_eq!(std::fs::metadata(&data).unwrap().len(), 16 << 20);
        assert_eq!(std::fs::metadata(&home).unwrap().len(), 4 << 20);

        // Guest writes land on both disks...
        std::fs::write(&data, b"scratch").unwrap();
        std::fs::write(&home, b"config").unwrap();
        // ...stop drops the data disk but never the home.
        m.discard_scratch_in(&dir).unwrap();
        assert!(!data.exists());
        assert_eq!(std::fs::read(&home).unwrap(), b"config");

        // A data disk left by a crash is replaced by a blank one at next start.
        std::fs::write(&data, b"stale").unwrap();
        m.prepare_disks_in(&dir).unwrap();
        assert_eq!(std::fs::metadata(&data).unwrap().len(), 16 << 20);
        assert_ne!(std::fs::read(&data).unwrap()[..5], *b"stale");
        assert_eq!(std::fs::read(&home).unwrap(), b"config");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn none_mode_recreates_and_discards_both_disks() {
        let dir = scratch_dir("none");
        let mut m = meta("demo", ssh::HOST_SSH_BASE_PORT);
        m.persist = Persist::None;
        m.disk = "8M".into();
        let (data, home) = (dir.join(storage::DATA_IMG), dir.join(storage::HOME_IMG));

        // Left over from a crash: both are replaced by blank disks.
        std::fs::write(&home, b"stale").unwrap();
        let d = m.prepare_disks_in(&dir).unwrap();
        assert_eq!(
            d,
            LaunchDisks {
                data: Some(data.clone()),
                home: Some(home.clone())
            }
        );
        assert_ne!(std::fs::read(&home).unwrap()[..5], *b"stale");

        m.discard_scratch_in(&dir).unwrap();
        assert!(!data.exists() && !home.exists());
        // Discarding twice (nothing left) is fine.
        m.discard_scratch_in(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn ssh_ports_taken_reads_other_vms_assignments() {
        let root = std::env::temp_dir().join(format!("sodabox-ports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_vm_port(&root, "alpha", 3522);
        write_vm_port(&root, "beta", 3524);

        // Every other VM's port, excluding the VM doing the asking.
        let mut taken = VmMeta::ssh_ports_taken_in(&root, "beta").unwrap();
        taken.sort_unstable();
        assert_eq!(taken, vec![3522]);

        let mut all = VmMeta::ssh_ports_taken_in(&root, "none").unwrap();
        all.sort_unstable();
        assert_eq!(all, vec![3522, 3524]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn allocate_ssh_port_fills_the_lowest_gap_and_reports_exhaustion() {
        let base = ssh::HOST_SSH_BASE_PORT;
        assert_eq!(VmMeta::allocate_ssh_port("demo", &[]).unwrap(), base);
        assert_eq!(
            VmMeta::allocate_ssh_port("demo", &[base, base + 2]).unwrap(),
            base + 1
        );

        let full: Vec<u16> = (0..ssh::HOST_SSH_PORTS).map(|i| base + i).collect();
        let err = VmMeta::allocate_ssh_port("demo", &full).unwrap_err();
        assert!(err.to_string().contains("no free host SSH port"), "{err}");
    }

    #[test]
    fn list_finds_only_vm_dirs_sorted() {
        let root = std::env::temp_dir().join(format!("sodabox-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // Missing root -> empty, not an error.
        assert!(VmMeta::list_in(&root).unwrap().is_empty());

        write_vm(&root, "beta");
        write_vm(&root, "alpha");
        // A stray file and a dir without meta.toml must be ignored.
        std::fs::write(root.join("loose.txt"), "x").unwrap();
        std::fs::create_dir_all(root.join("notavm")).unwrap();

        let vms = VmMeta::list_in(&root).unwrap();
        let names: Vec<_> = vms.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A scratch pair of roots for the `list_all` merge tests: `<base>/vms/`
    /// for definitions, `<base>/data/` for state.
    fn merge_roots(tag: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("sodabox-merge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (vms, data) = (base.join("vms"), base.join("data"));
        std::fs::create_dir_all(&vms).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        (vms, data)
    }

    /// Render `<vms>/<name>/definition.toml` as the module would (ADR-0022):
    /// 12 cpus / 4G mem / 8G disk / persist home, owned by `user`.
    fn write_definition(vms: &Path, name: &str, user: &str) {
        let dir = vms.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("definition.toml"),
            format!(
                "name = \"{name}\"\nuser = \"{user}\"\ncpus = 12\nmem = \"4G\"\n\
                 disk = \"8G\"\npersist = \"home\"\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn merge_shows_a_started_declaration_once_with_definition_shape() {
        let (vms, data) = merge_roots("once");
        write_definition(&vms, "agent", "eva");
        // Started at least once — but with a shape that predates the
        // definition (1 cpu / 512M): the host config is authoritative, so
        // the row must carry the definition's resources (ADR-0022).
        write_vm(&data, "agent");
        write_vm(&data, "side");

        let rows = list_all_in(&vms, &data, Some("eva")).unwrap();
        let labels: Vec<_> = rows.iter().map(|r| r.source_label()).collect();
        assert_eq!(labels, ["declared", "user"]);

        let agent = &rows[0];
        assert_eq!(agent.name, "agent");
        assert_eq!(agent.provenance, Provenance::Declared);
        assert!(agent.has_state);
        assert_eq!(
            (agent.cpus, agent.mem.as_str(), agent.disk.as_str()),
            (12, "4G", "8G")
        );
        assert_eq!(agent.persist, Persist::Home);

        let side = &rows[1];
        assert_eq!(side.provenance, Provenance::User);
        assert_eq!(side.cpus, 1); // from meta.toml, not a definition

        let _ = std::fs::remove_dir_all(vms.parent().unwrap());
    }

    #[test]
    fn a_never_started_declaration_lists_as_declared_only() {
        let (vms, data) = merge_roots("never");
        write_definition(&vms, "agent", "eva");

        let rows = list_all_in(&vms, &data, Some("eva")).unwrap();
        let [agent] = rows.as_slice() else {
            panic!("expected one row, got {rows:?}");
        };
        assert_eq!(agent.source_label(), "declared-never-started");
        assert!(!agent.has_state);
        // The definition still carries the shape, so the row is complete.
        assert_eq!(agent.cpus, 12);
        assert_eq!(agent.mem, "4G");

        let _ = std::fs::remove_dir_all(vms.parent().unwrap());
    }

    #[test]
    fn other_users_declarations_are_not_listed() {
        let (vms, data) = merge_roots("foreign");
        write_definition(&vms, "agent", "eva");
        write_definition(&vms, "buddy", "bob");
        write_vm(&data, "mine");

        let names = |user: Option<&str>| {
            list_all_in(&vms, &data, user)
                .unwrap()
                .into_iter()
                .map(|r| r.name)
                .collect::<Vec<_>>()
        };
        // Only this user's declaration merges; her own VM still shows.
        assert_eq!(names(Some("eva")), ["agent", "mine"]);
        assert_eq!(names(Some("bob")), ["buddy", "mine"]);
        // Without a user to attribute declarations to, none are listed —
        // the conservative side of the filter.
        assert_eq!(names(None), ["mine"]);

        let _ = std::fs::remove_dir_all(vms.parent().unwrap());
    }

    #[test]
    fn a_meta_named_like_a_foreign_declaration_stays_a_user_vm() {
        let (vms, data) = merge_roots("shadowed");
        // `agent` is declared for bob, but eva has a VM of that name: it is
        // eva's own VM, not a merge target for bob's definition.
        write_definition(&vms, "agent", "bob");
        write_vm(&data, "agent");

        let rows = list_all_in(&vms, &data, Some("eva")).unwrap();
        let [agent] = rows.as_slice() else {
            panic!("expected one row, got {rows:?}");
        };
        assert_eq!(agent.provenance, Provenance::User);
        assert_eq!(agent.source_label(), "user");
        assert_eq!(agent.cpus, 1); // meta.toml's shape, no definition applied

        let _ = std::fs::remove_dir_all(vms.parent().unwrap());
    }

    #[test]
    fn list_all_on_missing_roots_is_empty() {
        let base =
            std::env::temp_dir().join(format!("sodabox-merge-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            list_all_in(&base.join("vms"), &base.join("data"), Some("eva"))
                .unwrap()
                .is_empty()
        );
    }

    /// A declared VM's definition (ADR-0022), shaped like the ADR's example.
    fn definition(name: &str) -> VmDefinition {
        VmDefinition {
            name: name.to_string(),
            user: "eva".to_string(),
            cpus: 12,
            mem: "4G".to_string(),
            disk: "8G".to_string(),
            home_disk: Some("1G".to_string()),
            persist: Persist::Home,
        }
    }

    #[test]
    fn first_start_materializes_the_record_from_the_definition() {
        let root = scratch_dir("materialize");
        // Another VM owns the lowest port, so the allocation must skip it —
        // the same allocator `create` uses, with the same state to avoid.
        write_vm_port(&root, "other", ssh::HOST_SSH_BASE_PORT);

        let meta = VmMeta::ensure_for_definition_in(&definition("agent"), &root).unwrap();
        assert_eq!(meta.name, "agent");
        assert_eq!(meta.cpus, 12);
        assert_eq!(meta.mem, "4G");
        assert_eq!(meta.disk, "8G");
        assert_eq!(meta.home_disk(), "1G");
        assert_eq!(meta.persist, Persist::Home);
        assert_eq!(meta.ssh_port, ssh::HOST_SSH_BASE_PORT + 1);
        // Collections are not part of a definition.
        assert!(meta.dotfiles.is_empty());
        // The record is on disk, exactly as `create` would have written it.
        assert_eq!(VmMeta::load_in(&root, "agent").unwrap(), meta);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn first_start_provisions_the_kept_disks_like_create() {
        let root = scratch_dir("provision");
        let dir = root.join("agent");

        // persist = full: both disks are kept, so both are provisioned.
        // `prepare_disks` alone cannot do this — its missing-`data.img` case
        // is the diskless boot of a user VM whose disk was deleted, and the
        // first start of a declared VM must not boot diskless.
        let mut full = definition("agent");
        full.persist = Persist::Full;
        VmMeta::ensure_for_definition_in(&full, &root).unwrap();
        assert_eq!(
            std::fs::metadata(dir.join(storage::DATA_IMG))
                .unwrap()
                .len(),
            8 << 30
        );
        assert_eq!(
            std::fs::metadata(dir.join(storage::HOME_IMG))
                .unwrap()
                .len(),
            1 << 30
        );

        // persist = home: only the home disk is kept; the data disk is
        // scratch, made fresh by `prepare_disks` at every boot.
        std::fs::remove_dir_all(&dir).unwrap();
        VmMeta::ensure_for_definition_in(&definition("agent"), &root).unwrap();
        assert!(!dir.join(storage::DATA_IMG).exists());
        assert_eq!(
            std::fs::metadata(dir.join(storage::HOME_IMG))
                .unwrap()
                .len(),
            1 << 30
        );

        // persist = none: both disks are scratch; nothing is provisioned.
        std::fs::remove_dir_all(&dir).unwrap();
        let mut none = definition("agent");
        none.persist = Persist::None;
        VmMeta::ensure_for_definition_in(&none, &root).unwrap();
        assert!(!dir.join(storage::DATA_IMG).exists());
        assert!(!dir.join(storage::HOME_IMG).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_re_start_never_provisions_a_deleted_disk() {
        // A VM that already has a record — an adopted user VM, or a declared
        // VM after a disk was deleted — keeps today's semantics: a `full`
        // VM whose `data.img` is gone boots diskless rather than silently
        // starting over on a fresh one. Provisioning is a first-start act.
        let root = scratch_dir("no-reprovision");
        let mut full = definition("agent");
        full.persist = Persist::Full;
        let first = VmMeta::ensure_for_definition_in(&full, &root).unwrap();
        std::fs::remove_file(root.join("agent").join(storage::DATA_IMG)).unwrap();

        let again = VmMeta::ensure_for_definition_in(&full, &root).unwrap();
        assert_eq!(again, first);
        assert!(!root.join("agent").join(storage::DATA_IMG).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn second_start_is_idempotent_and_keeps_the_assignment() {
        let root = scratch_dir("idempotent");
        let first = VmMeta::ensure_for_definition_in(&definition("agent"), &root).unwrap();
        let file = root.join("agent").join("meta.toml");
        let before = std::fs::read_to_string(&file).unwrap();

        let second = VmMeta::ensure_for_definition_in(&definition("agent"), &root).unwrap();
        // Same record, same file: nothing to update, so nothing is rewritten.
        assert_eq!(second, first);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_definition_change_applies_at_the_next_start() {
        let root = scratch_dir("reshape");
        let first = VmMeta::ensure_for_definition_in(&definition("agent"), &root).unwrap();

        // The host config changed (more cpus, less disk, no home disk kept,
        // persist none): the next start boots the new shape, while the
        // record keeps what only the data dir knows.
        let mut def = definition("agent");
        def.cpus = 2;
        def.mem = "2G".to_string();
        def.disk = "4G".to_string();
        def.home_disk = None;
        def.persist = Persist::None;
        let meta = VmMeta::ensure_for_definition_in(&def, &root).unwrap();
        assert_eq!(meta.cpus, 2);
        assert_eq!(meta.mem, "2G");
        assert_eq!(meta.disk, "4G");
        assert_eq!(meta.home_disk, None);
        assert_eq!(meta.persist, Persist::None);
        assert_eq!(meta.ssh_port, first.ssh_port);
        assert_eq!(meta.created, first.created);
        // And the on-disk record no longer lies about the shape.
        assert_eq!(VmMeta::load_in(&root, "agent").unwrap(), meta);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_adopted_user_vm_keeps_port_created_and_dotfiles() {
        let root = scratch_dir("adopt");
        // A user VM of the same name, with its own assignment, creation time,
        // dotfile record and policy file — state the definition must not touch.
        let mut mine = meta("agent", 3600);
        mine.created = 1_234_567_890;
        mine.dotfiles = vec!["claudecode".to_string()];
        mine.save_in(&root).unwrap();
        std::fs::write(root.join("agent").join("policy.toml"), "# overlay\n").unwrap();

        let meta = VmMeta::ensure_for_definition_in(&definition("agent"), &root).unwrap();
        // The shape is the declared one now…
        assert_eq!(meta.cpus, 12);
        assert_eq!(meta.mem, "4G");
        // …while everything the data dir owns survives (ADR-0022 adoption).
        assert_eq!(meta.ssh_port, 3600);
        assert_eq!(meta.created, 1_234_567_890);
        assert_eq!(meta.dotfiles, ["claudecode".to_string()]);
        assert!(root.join("agent").join("policy.toml").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
