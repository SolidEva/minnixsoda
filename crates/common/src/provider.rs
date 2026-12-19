//! Inference providers (ADR-0020): where the gateway sends a model alias's
//! requests, and how it authenticates there.
//!
//! A provider is a TOML file in one of two places — the definitions root's
//! [`paths::system_providers_dir`] (declared in the host config by the NixOS
//! module, ADR-0022) or the user's own [`paths::providers_dir`] — host-wide
//! and never copied into a VM. It holds the *how* (endpoint, API kind,
//! credential source); a VM's `policy.toml` holds the *what* (which aliases
//! use it). sodabox stores no secret itself: the credential comes from a
//! command or an environment variable when the gateway first needs it.
//!
//! Which files a lookup sees depends on who is asking ([`Provenance`]): a
//! VM resolves the one dir its [`Provenance::for_vm`] says — the definitions
//! root's for a VM declared in the host config, the user's own otherwise —
//! while host-level commands (`soda provider ls|show|test`) see both, the
//! host definition winning on a collision.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::{definition::VmDefinition, profile};

/// The API a provider speaks upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderApi {
    /// OpenAI-compatible Chat Completions (OpenAI, OpenRouter, vLLM,
    /// Ollama's `/v1`, …). `base_url` ends in the version path, e.g. `…/v1`.
    Openai,
    /// Mistral's API: Chat Completions like `openai`, with Mistral's own
    /// usage reporting. `base_url` is e.g. `https://api.mistral.ai/v1`.
    Mistral,
    /// Ollama's native API (`/api/chat`, `/api/generate`). `base_url` is the
    /// server root, e.g. `http://127.0.0.1:11434`.
    Ollama,
}

impl std::fmt::Display for ProviderApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ProviderApi::Openai => "openai",
            ProviderApi::Mistral => "mistral",
            ProviderApi::Ollama => "ollama",
        })
    }
}

/// How the gateway authenticates to the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// Header that carries the credential (default `authorization`).
    #[serde(default = "default_auth_header")]
    pub header: String,
    /// Prefix before the credential, e.g. `Bearer` (the default for the
    /// `authorization` header). Set to `""` for none.
    #[serde(default)]
    pub scheme: Option<String>,
    /// Command whose trimmed stdout is the credential, e.g.
    /// `["pass", "show", "llm/mistral"]`.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Environment variable of the supervisor that holds the credential.
    #[serde(default)]
    pub env: Option<String>,
}

fn default_auth_header() -> String {
    "authorization".to_string()
}

/// Where a provider file lives: declared in the host config (rendered under
/// the definitions root by the NixOS module, ADR-0022) or the user's own
/// config dir. The label `soda provider ls` marks rows with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Provenance {
    /// `<system_root>/providers/` — host config, read-only by construction.
    Host,
    /// `$XDG_CONFIG_HOME/sodabox/providers/` — the user's own.
    User,
}

impl Provenance {
    /// The one providers dir this provenance's files live in.
    pub fn dir(self) -> PathBuf {
        match self {
            Provenance::Host => paths::system_providers_dir(),
            Provenance::User => paths::providers_dir(),
        }
    }

    /// `<dir>/<name>.toml`. `name` must already have passed
    /// [`validate_name`].
    pub fn path(self, name: &str) -> PathBuf {
        self.dir().join(format!("{name}.toml"))
    }

    /// The label `soda provider ls` marks rows with.
    pub fn as_str(self) -> &'static str {
        match self {
            Provenance::Host => "host",
            Provenance::User => "user",
        }
    }

    /// Which providers `vm` resolves names from (ADR-0022): the definitions
    /// root's for a VM declared in the host config, the user's own otherwise.
    /// For now a declared VM deliberately does **not** fall back to the
    /// user's dir — the host config is the whole source of truth for a
    /// declared VM's providers until base ∪ overlay policy lands — and a
    /// user VM keeps using only its own dir, exactly as before. A definition
    /// that exists but does not load is an error, never silently a user VM
    /// ([`VmDefinition::declared`]).
    pub fn for_vm(vm: &str) -> Result<Provenance, String> {
        match VmDefinition::declared(vm) {
            Ok(Some(_)) => Ok(Provenance::Host),
            Ok(None) => Ok(Provenance::User),
            Err(e) => Err(format!(
                "checking whether '{vm}' is declared in the host config: {e}"
            )),
        }
    }
}

impl Auth {
    /// The prefix written before the credential.
    pub fn scheme(&self) -> &str {
        match &self.scheme {
            Some(s) => s,
            None if self.header.eq_ignore_ascii_case("authorization") => "Bearer",
            None => "",
        }
    }
}

/// A provider file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSpec {
    #[serde(default)]
    pub description: Option<String>,
    pub api: ProviderApi,
    pub base_url: String,
    #[serde(default)]
    pub auth: Option<Auth>,
}

/// A loaded, validated provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provider {
    pub name: String,
    pub spec: ProviderSpec,
}

impl Provider {
    /// Parse and validate a provider named `name` from `text`.
    pub fn parse(name: &str, text: &str) -> Result<Provider, String> {
        validate_name(name)?;
        let spec: ProviderSpec =
            toml::from_str(text).map_err(|e| format!("provider '{name}': {e}"))?;
        let url = &spec.base_url;
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(format!(
                "provider '{name}': base_url must start with http:// or https://"
            ));
        }
        if let Some(auth) = &spec.auth {
            match (&auth.command, &auth.env) {
                (Some(cmd), None) if !cmd.is_empty() => {}
                (None, Some(var)) if !var.is_empty() => {}
                _ => {
                    return Err(format!(
                        "provider '{name}': auth needs exactly one of `command` or `env`"
                    ))
                }
            }
            if auth.header.is_empty() || !auth.header.bytes().all(is_header_name_byte) {
                return Err(format!("provider '{name}': invalid auth header name"));
            }
        }
        Ok(Provider {
            name: name.to_string(),
            spec,
        })
    }

    /// Load, parse and validate the provider named `name` from
    /// `<dir>/<name>.toml` — the hermetic core of every lookup below.
    pub fn load_in(dir: &Path, name: &str) -> Result<Provider, String> {
        validate_name(name)?;
        let path = dir.join(format!("{name}.toml"));
        let text = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("no provider '{name}' (expected {})", path.display())
            }
            _ => format!("reading {}: {e}", path.display()),
        })?;
        Provider::parse(name, &text)
    }

    /// The provider `vm`'s gateway sends a model alias's requests to: the one
    /// dir that VM resolves ([`Provenance::for_vm`]), looked up exactly the
    /// way the gateway will — so `model ls` labels and missing-provider
    /// warnings can never point at a file the gateway would not read.
    pub fn load_for_vm(vm: &str, name: &str) -> Result<Provider, String> {
        let dir = Provenance::for_vm(vm)?.dir();
        Self::load_in(&dir, name)
    }

    /// The host-level lookup of `soda provider show|test` and completions:
    /// the definitions root first, then the user's dir — the host definition
    /// wins, user files fill the gaps (ADR-0022). A host file that exists but
    /// does not validate is an error, never silently shadowed by a user
    /// file with the same name.
    pub fn resolve(name: &str) -> Result<(Provider, Provenance), String> {
        validate_name(name)?;
        for provenance in [Provenance::Host, Provenance::User] {
            if provenance.path(name).is_file() {
                return Self::load_in(&provenance.dir(), name).map(|p| (p, provenance));
            }
        }
        Err(format!(
            "no provider '{name}' (expected {} or {})",
            Provenance::Host.path(name).display(),
            Provenance::User.path(name).display(),
        ))
    }
}

/// RFC 9110 token characters, the bytes a header name may have.
fn is_header_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// A provider name follows the profile name rules (it becomes a file name).
pub fn validate_name(name: &str) -> Result<(), String> {
    profile::validate_name(name).map_err(|_| {
        format!("invalid provider name '{name}': use lowercase letters, digits, '-' and '_'")
    })
}

/// Names of the providers in `dir`, sorted. A missing dir is an empty list.
pub fn list_in(dir: &Path) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") || !path.is_file() {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if validate_name(stem).is_ok() {
                names.push(stem.to_string());
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Every provider visible at host level (ADR-0022), sorted by name: the
/// definitions root's and the user's, the host definition winning on a
/// collision — a host file that exists but does not validate still wins, so
/// it surfaces instead of being silently shadowed by a user file. What
/// `soda provider ls` lists and completions offer.
pub fn list_all() -> std::io::Result<Vec<(String, Provenance)>> {
    let mut out: Vec<(String, Provenance)> = list_in(&Provenance::Host.dir())?
        .into_iter()
        .map(|name| (name, Provenance::Host))
        .collect();
    for name in list_in(&Provenance::User.dir())? {
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, Provenance::User));
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISTRAL: &str = r#"
description = "Mistral La Plateforme"
api = "mistral"
base_url = "https://api.mistral.ai/v1"
auth = { command = ["pass", "show", "llm/mistral"] }
"#;

    #[test]
    fn parses_a_provider_with_command_auth() {
        let p = Provider::parse("mistral", MISTRAL).unwrap();
        assert_eq!(p.spec.api, ProviderApi::Mistral);
        let auth = p.spec.auth.unwrap();
        assert_eq!(auth.header, "authorization");
        assert_eq!(auth.scheme(), "Bearer");
    }

    #[test]
    fn local_ollama_needs_no_auth() {
        let p = Provider::parse(
            "local",
            "api = \"ollama\"\nbase_url = \"http://127.0.0.1:11434\"\n",
        )
        .unwrap();
        assert!(p.spec.auth.is_none());
    }

    #[test]
    fn custom_header_has_no_default_scheme() {
        let text = "api = \"openai\"\nbase_url = \"https://x.test/v1\"\n\
                    auth = { header = \"x-api-key\", env = \"KEY\" }\n";
        let auth = Provider::parse("x", text).unwrap().spec.auth.unwrap();
        assert_eq!(auth.scheme(), "");
    }

    #[test]
    fn rejects_bad_files() {
        // Unknown key.
        assert!(Provider::parse(
            "a",
            "api = \"openai\"\nbase_url = \"https://x/v1\"\nkey = \"s\"\n"
        )
        .is_err());
        // Unknown API kind.
        assert!(Provider::parse("a", "api = \"anthropic\"\nbase_url = \"https://x\"\n").is_err());
        // Not an http(s) URL.
        assert!(Provider::parse("a", "api = \"openai\"\nbase_url = \"file:///x\"\n").is_err());
        // Both or neither credential source.
        let both = "api = \"openai\"\nbase_url = \"https://x\"\n\
                    auth = { command = [\"a\"], env = \"B\" }\n";
        assert!(Provider::parse("a", both).is_err());
        let neither = "api = \"openai\"\nbase_url = \"https://x\"\nauth = {}\n";
        assert!(Provider::parse("a", neither).is_err());
        // Header injection via the header name.
        let bad_header = "api = \"openai\"\nbase_url = \"https://x\"\n\
                          auth = { header = \"a\\r\\nb\", env = \"K\" }\n";
        assert!(Provider::parse("a", bad_header).is_err());
        // Path traversal via the name.
        assert!(Provider::parse("../x", MISTRAL).is_err());
    }

    /// The byte shape the NixOS module renders (ADR-0022): the `[auth]`
    /// section form, with the default header and `None`s omitted. The module
    /// pins the same bytes from its side (nix/tests/module-render.nix);
    /// `deny_unknown_fields` here is what makes any drift a load error.
    #[test]
    fn parses_the_module_rendered_shape() {
        let full = "\
description = \"Mistral La Plateforme\"\napi = \"mistral\"\nbase_url = \"https://api.mistral.ai/v1\"\n\n[auth]\nscheme = \"Bearer\"\ncommand = [\"pass\", \"show\", \"llm/mistral\"]\n";
        let p = Provider::parse("mistral", full).unwrap();
        assert_eq!(p.spec.description.as_deref(), Some("Mistral La Plateforme"));
        let auth = p.spec.auth.unwrap();
        // The omitted header parses back to its default.
        assert_eq!(auth.header, "authorization");
        assert_eq!(auth.scheme(), "Bearer");
        assert_eq!(
            auth.command,
            Some(vec![
                "pass".to_string(),
                "show".to_string(),
                "llm/mistral".to_string()
            ])
        );
        assert_eq!(auth.env, None);

        // The minimal shape: no auth section at all (local Ollama).
        let minimal = "api = \"ollama\"\nbase_url = \"http://127.0.0.1:11434\"\n";
        let p = Provider::parse("local", minimal).unwrap();
        assert_eq!(p.spec.api, ProviderApi::Ollama);
        assert!(p.spec.auth.is_none());

        // A custom header with an env credential, no scheme.
        let custom = "\
api = \"openai\"\nbase_url = \"https://vector.example/v1\"\n\n[auth]\nheader = \"x-api-key\"\nenv = \"VECTOR_KEY\"\n";
        let auth = Provider::parse("vector", custom)
            .unwrap()
            .spec
            .auth
            .unwrap();
        assert_eq!(auth.header, "x-api-key");
        assert_eq!(auth.scheme(), "");
        assert_eq!(auth.env.as_deref(), Some("VECTOR_KEY"));
    }

    /// Scratch base for the resolution tests: `<base>/defs/` is pointed at
    /// with `SODABOX_SYSTEM_DIR`, `<base>/config/` with `XDG_CONFIG_HOME`.
    /// Callers must hold [`crate::paths::ENV_LOCK`] — the guards mutate
    /// process-global env.
    fn fixture(tag: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("sodabox-providers-{tag}-{}", std::process::id()));
        let _ = crate::paths::remove_dir_quiet(&base);
        std::fs::create_dir_all(base.join("defs/vms/agent")).unwrap();
        std::fs::create_dir_all(base.join("config/sodabox/providers")).unwrap();
        base
    }

    /// Point `SODABOX_SYSTEM_DIR` at `dir` until dropped. Only take while
    /// holding [`crate::paths::ENV_LOCK`].
    struct SystemDirGuard(Option<std::ffi::OsString>);

    impl SystemDirGuard {
        fn set(dir: &Path) -> SystemDirGuard {
            let guard = SystemDirGuard(std::env::var_os("SODABOX_SYSTEM_DIR"));
            std::env::set_var("SODABOX_SYSTEM_DIR", dir);
            guard
        }
    }

    impl Drop for SystemDirGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("SODABOX_SYSTEM_DIR", v),
                None => std::env::remove_var("SODABOX_SYSTEM_DIR"),
            }
        }
    }

    /// A valid `definition.toml` for `agent` under the fixture's defs root.
    const DEFINITION: &str = "\
name = \"agent\"\nuser = \"alice\"\ncpus = 1\nmem = \"2048M\"\ndisk = \"8G\"\npersist = \"full\"\n";

    const HOST_FILE: &str = "api = \"ollama\"\nbase_url = \"http://host.test:1\"\n";
    const USER_FILE: &str = "api = \"ollama\"\nbase_url = \"http://user.test:1\"\n";

    #[test]
    fn a_declared_vm_reads_only_the_definitions_root() {
        let _guard = crate::paths::ENV_LOCK.lock().unwrap();
        let base = fixture("declared");
        let _env = crate::paths::ConfigHomeGuard::set(&base.join("config"));
        let _sys = SystemDirGuard::set(&base.join("defs"));
        std::fs::write(base.join("defs/vms/agent/definition.toml"), DEFINITION).unwrap();
        std::fs::create_dir_all(base.join("defs/providers")).unwrap();
        std::fs::write(base.join("defs/providers/p.toml"), HOST_FILE).unwrap();
        std::fs::write(base.join("config/sodabox/providers/p.toml"), USER_FILE).unwrap();

        // The VM's lookup sees the host file…
        assert_eq!(Provenance::for_vm("agent").unwrap(), Provenance::Host);
        let p = Provider::load_for_vm("agent", "p").unwrap();
        assert_eq!(p.spec.base_url, "http://host.test:1");
        // …and never the user's, not even to fill a gap: a host-only name
        // is missing for the declared VM (ADR-0022, for now).
        std::fs::remove_file(base.join("defs/providers/p.toml")).unwrap();
        assert!(Provider::load_for_vm("agent", "p").is_err());
        let _ = crate::paths::remove_dir_quiet(&base);
    }

    #[test]
    fn a_user_vm_reads_only_its_own_dir() {
        let _guard = crate::paths::ENV_LOCK.lock().unwrap();
        let base = fixture("user-vm");
        let _env = crate::paths::ConfigHomeGuard::set(&base.join("config"));
        let _sys = SystemDirGuard::set(&base.join("defs"));
        // No definition: the name is not declared, the user's dir is the
        // whole world — and a same-named host file must not win or fill.
        std::fs::create_dir_all(base.join("defs/providers")).unwrap();
        std::fs::write(base.join("defs/providers/p.toml"), HOST_FILE).unwrap();
        std::fs::write(base.join("config/sodabox/providers/p.toml"), USER_FILE).unwrap();

        assert_eq!(Provenance::for_vm("agent").unwrap(), Provenance::User);
        let p = Provider::load_for_vm("agent", "p").unwrap();
        assert_eq!(p.spec.base_url, "http://user.test:1");
        std::fs::remove_file(base.join("config/sodabox/providers/p.toml")).unwrap();
        assert!(Provider::load_for_vm("agent", "p").is_err());
        let _ = crate::paths::remove_dir_quiet(&base);
    }

    #[test]
    fn a_broken_definition_is_an_error_not_a_user_vm() {
        let _guard = crate::paths::ENV_LOCK.lock().unwrap();
        let base = fixture("broken");
        let _env = crate::paths::ConfigHomeGuard::set(&base.join("config"));
        let _sys = SystemDirGuard::set(&base.join("defs"));
        std::fs::write(base.join("defs/vms/agent/definition.toml"), "# broken\n").unwrap();
        std::fs::write(base.join("config/sodabox/providers/p.toml"), USER_FILE).unwrap();

        let err = Provenance::for_vm("agent").unwrap_err();
        assert!(err.contains("declared in the host config"), "{err}");
        assert!(Provider::load_for_vm("agent", "p")
            .unwrap_err()
            .contains("declared"));
        let _ = crate::paths::remove_dir_quiet(&base);
    }

    #[test]
    fn host_level_resolution_host_wins_user_fills_gaps() {
        let _guard = crate::paths::ENV_LOCK.lock().unwrap();
        let base = fixture("resolve");
        let _env = crate::paths::ConfigHomeGuard::set(&base.join("config"));
        let _sys = SystemDirGuard::set(&base.join("defs"));
        std::fs::create_dir_all(base.join("defs/providers")).unwrap();
        std::fs::write(base.join("defs/providers/p.toml"), HOST_FILE).unwrap();
        std::fs::write(base.join("config/sodabox/providers/p.toml"), USER_FILE).unwrap();

        // The host definition wins on a collision…
        let (p, provenance) = Provider::resolve("p").unwrap();
        assert_eq!(provenance, Provenance::Host);
        assert_eq!(p.spec.base_url, "http://host.test:1");
        // …the user's fills a gap…
        std::fs::remove_file(base.join("defs/providers/p.toml")).unwrap();
        let (p, provenance) = Provider::resolve("p").unwrap();
        assert_eq!(provenance, Provenance::User);
        assert_eq!(p.spec.base_url, "http://user.test:1");
        // …and a file that exists but does not validate is never shadowed.
        std::fs::write(base.join("defs/providers/p.toml"), "not toml at all\n").unwrap();
        assert!(Provider::resolve("p").is_err());
        // Both missing: the error names both places to look.
        std::fs::remove_file(base.join("defs/providers/p.toml")).unwrap();
        std::fs::remove_file(base.join("config/sodabox/providers/p.toml")).unwrap();
        let err = Provider::resolve("p").unwrap_err();
        assert!(err.contains("expected"), "{err}");
        assert!(err.contains("defs/providers/p.toml"), "{err}");
        assert!(err.contains("config/sodabox/providers/p.toml"), "{err}");
        let _ = crate::paths::remove_dir_quiet(&base);
    }

    #[test]
    fn list_all_merges_both_dirs_with_host_precedence() {
        let _guard = crate::paths::ENV_LOCK.lock().unwrap();
        let base = fixture("list");
        let _env = crate::paths::ConfigHomeGuard::set(&base.join("config"));
        let _sys = SystemDirGuard::set(&base.join("defs"));
        let host = base.join("defs/providers");
        let user = base.join("config/sodabox/providers");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("a.toml"), HOST_FILE).unwrap();
        std::fs::write(host.join("b.toml"), HOST_FILE).unwrap();
        std::fs::write(user.join("b.toml"), USER_FILE).unwrap();
        std::fs::write(user.join("c.toml"), USER_FILE).unwrap();
        // Not a provider: wrong extension and an invalid name are skipped.
        std::fs::write(user.join("d.txt"), USER_FILE).unwrap();
        std::fs::write(user.join("Bad.toml"), USER_FILE).unwrap();

        assert_eq!(
            list_all().unwrap(),
            vec![
                ("a".to_string(), Provenance::Host),
                ("b".to_string(), Provenance::Host),
                ("c".to_string(), Provenance::User),
            ]
        );
        let _ = crate::paths::remove_dir_quiet(&base);
    }
}
