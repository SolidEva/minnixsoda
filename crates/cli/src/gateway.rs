//! The inference gateway's verbs (ADR-0020): `soda gateway`, `soda provider`,
//! `soda model` and `soda quota`.
//!
//! Gateway settings and model aliases are policy, so they go through the same
//! persist-then-push path as `soda policy allow` ([`crate::apply_edit`]). Token
//! grants are not policy: they are appended to the VM's quota ledger, and a
//! running supervisor is told to re-read it.

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;

use minnixsoda_common::event::now_ts;
use minnixsoda_common::policy::{MergeReport, ModelChange, QuotaMode, VmPolicy};
use minnixsoda_common::protocol::{Request, Response};
use minnixsoda_common::provider::{self, Provenance, Provider};
use minnixsoda_common::quota::{self, Balances, Entry, Ledger, Reason};
use minnixsoda_supervisor::control::ControlClient;

use crate::{apply_edit, complete, is_not_running, resolve_vm, rt};

#[derive(Subcommand)]
pub enum GatewayAction {
    /// switch the gateway on (access also needs `soda policy allow service inference`)
    Enable {
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
    /// switch the gateway off
    Disable {
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ProviderAction {
    /// list the providers on this host — declared in the host config and
    /// the user's own, marked host/user
    Ls,
    /// print a provider file
    Show {
        #[arg(add = ArgValueCandidates::new(complete::providers))]
        name: String,
    },
    /// check the credential and the endpoint, and list the provider's models
    /// (costs no tokens)
    Test {
        #[arg(add = ArgValueCandidates::new(complete::providers))]
        name: String,
        /// also check that this upstream model is offered
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ModelAction {
    /// list a VM's model aliases
    Ls {
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
    /// add an alias, or re-point an existing one (its balance is kept)
    Add {
        /// the name the guest uses, e.g. foo:13b
        alias: String,
        /// <provider>/<upstream model>, e.g. local/the_actual_foo:13b
        target: String,
        /// balance the alias starts with on first use, e.g. 500k (default 0)
        #[arg(long)]
        initial_quota: Option<String>,
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
    /// remove an alias (its ledger history is kept)
    Rm {
        #[arg(add = ArgValueCandidates::new(complete::models))]
        alias: String,
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum QuotaAction {
    /// show token balances
    Show {
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
    /// grant tokens to an alias, e.g. `soda quota grant foo:13b 2M`
    Grant {
        #[arg(add = ArgValueCandidates::new(complete::models))]
        alias: String,
        /// a count like 1500, 500k or 2M
        tokens: String,
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
    /// stop metering an alias, or the whole VM if no alias is given
    Unlimited {
        #[arg(add = ArgValueCandidates::new(complete::models))]
        alias: Option<String>,
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
    /// meter an alias again, or the whole VM if no alias is given
    Limited {
        #[arg(add = ArgValueCandidates::new(complete::models))]
        alias: Option<String>,
        #[arg(long, add = ArgValueCandidates::new(complete::vms))]
        vm: Option<String>,
    },
}

/// Tell the user about aliases a profile wanted to add but the VM already had
/// with other settings (the VM's own stay).
pub fn warn_conflicts(profile: &str, report: &MergeReport) {
    for alias in &report.conflicts {
        println!(
            "warning: profile '{profile}': kept the VM's own alias '{alias}' \
             (change it with `soda model add`)"
        );
    }
}

/// Tell the user about aliases whose provider file this VM doesn't resolve
/// (yet): requests for them fail until it exists. The check is the VM's own
/// lookup ([`Provider::load_for_vm`]), so a warning can never point at a
/// file the VM's gateway would not read — and the hint says where the file
/// belongs: a declared VM's providers come from the host config (ADR-0022),
/// a user VM's from its own config dir.
///
/// A definition that exists but does not load never gets this far in
/// practice — `create` and the policy-verbs gate refuse it loudly first —
/// but this is a `pub` helper, and a skipped check must not read as "all
/// providers present", so that branch warns too.
pub fn warn_missing_providers(vm: &str, policy: &VmPolicy) {
    let provenance = match Provenance::for_vm(vm) {
        Ok(provenance) => provenance,
        Err(e) => {
            println!("warning: provider availability for '{vm}' was not checked: {e}");
            return;
        }
    };
    let mut missing: Vec<&str> = policy
        .models
        .iter()
        .map(|m| m.provider.as_str())
        .filter(|p| Provider::load_in(&provenance.dir(), p).is_err())
        .collect();
    missing.sort_unstable();
    missing.dedup();
    for p in missing {
        match provenance {
            Provenance::Host => println!(
                "warning: no provider '{p}' declared in the host config yet; \
                 add minnixsoda.providers.{p} and rebuild"
            ),
            Provenance::User => println!(
                "warning: no provider '{p}' on this host yet; add {}",
                provenance.path(p).display()
            ),
        }
    }
}

/// The refusal the gateway/model/quota-mode verbs share for a VM declared
/// in the host config (ADR-0022): the gateway settings and the alias table
/// come from `minnixsoda.vms.<vm>.gateway` — the base owns them, and a
/// runtime overlay covers egress rules only, so no runtime verb may change
/// them. `quota grant` still works: the ledger is state, not policy.
pub(crate) fn refuse_declared_gateway_edit(vm: &str) -> anyhow::Result<()> {
    if crate::is_declared(vm)? {
        anyhow::bail!(
            "VM '{vm}' is declared in the host config — its gateway settings and model \
             aliases come from minnixsoda.vms.{vm}.gateway and cannot be changed at \
             runtime (a runtime overlay covers egress rules only); `soda quota grant` \
             still works, being state rather than policy"
        );
    }
    Ok(())
}

/// `soda gateway enable|disable`.
pub fn gateway(action: GatewayAction) -> anyhow::Result<()> {
    let (enable, vm) = match action {
        GatewayAction::Enable { vm } => (true, vm),
        GatewayAction::Disable { vm } => (false, vm),
    };
    let vm = resolve_vm(vm)?;
    refuse_declared_gateway_edit(&vm)?;
    apply_edit(&vm, |file| {
        if !file
            .set_gateway_enabled(enable)
            .map_err(|e| anyhow::anyhow!(e))?
        {
            return Ok(None);
        }
        let policy = file.policy().map_err(|e| anyhow::anyhow!(e))?;
        if enable && !policy.allows_service(minnixsoda_common::policy::INFERENCE_SERVICE) {
            println!(
                "note: the guest can't reach it yet; grant access with `soda policy allow service inference --vm {vm}`"
            );
        }
        Ok(Some(format!(
            "gateway {}",
            if enable { "enabled" } else { "disabled" }
        )))
    })
}

/// `soda provider ls|show`.
pub fn provider(action: ProviderAction) -> anyhow::Result<()> {
    match action {
        ProviderAction::Ls => {
            let names = provider::list_all()?;
            if names.is_empty() {
                println!(
                    "no providers in {} or {}",
                    Provenance::Host.dir().display(),
                    Provenance::User.dir().display(),
                );
                return Ok(());
            }
            for (name, provenance) in names {
                match Provider::load_in(&provenance.dir(), &name) {
                    Ok(p) => println!(
                        "{name:<20} {:<4} {:<8} {:<40} {}",
                        provenance.as_str(),
                        p.spec.api,
                        p.spec.base_url,
                        auth_source(&p)
                    ),
                    Err(e) => println!("{name:<20} {:<4} invalid: {e}", provenance.as_str()),
                }
            }
            Ok(())
        }
        ProviderAction::Show { name } => {
            // Validates the file too; it holds no secret, only where to get
            // one. The provenance goes to stderr so stdout stays exactly
            // the file.
            let (_, provenance) = Provider::resolve(&name).map_err(|e| anyhow::anyhow!(e))?;
            eprintln!(
                "provider '{name}' ({}) at {}",
                provenance.as_str(),
                provenance.path(&name).display()
            );
            print!("{}", std::fs::read_to_string(provenance.path(&name))?);
            Ok(())
        }
        ProviderAction::Test { name, model } => provider_test(&name, model.as_deref()),
    }
}

/// How many model names `provider test` prints.
const MODELS_SHOWN: usize = 20;

/// `soda provider test <name> [--model X]`: the credential, the endpoint and
/// the model list, one line each; fails (non-zero exit) at the first problem.
fn provider_test(name: &str, model: Option<&str>) -> anyhow::Result<()> {
    use minnixsoda_gateway::probe::{self, ProbeError};

    let (p, provenance) = Provider::resolve(name).map_err(|e| anyhow::anyhow!(e))?;
    println!(
        "provider '{name}' ({}, {} API, {})",
        provenance.as_str(),
        p.spec.api,
        p.spec.base_url
    );
    let result = rt()?.block_on(probe::probe(&p));
    let probe = match result {
        Ok(probe) => probe,
        Err(e) => {
            let (step, hint) = match &e {
                ProbeError::Credential(_) => (
                    "credential",
                    "check the provider's auth.command or auth.env",
                ),
                ProbeError::Rejected(..) => ("credential", "the provider refused the credential"),
                ProbeError::Unreachable(_) => ("endpoint", "check base_url and the host's network"),
                ProbeError::Http(..) | ProbeError::BadResponse(_) => (
                    "endpoint",
                    "check base_url (it includes the version path for openai/mistral)",
                ),
            };
            println!("  {step:<11} FAILED: {e}");
            anyhow::bail!("provider '{name}' failed its test: {hint}");
        }
    };
    let credential = if probe.credential {
        format!("ok ({})", auth_source(&p))
    } else {
        "not needed".to_string()
    };
    println!("  {:<11} {credential}", "credential");
    println!(
        "  {:<11} ok: {} in {} ms",
        "endpoint", probe.status, probe.latency_ms
    );
    let mut shown: Vec<&str> = probe.models.iter().map(String::as_str).collect();
    shown.sort_unstable();
    let more = shown.len().saturating_sub(MODELS_SHOWN);
    shown.truncate(MODELS_SHOWN);
    let tail = if more > 0 {
        format!(", … ({more} more)")
    } else {
        String::new()
    };
    println!(
        "  {:<11} {} offered: {}{tail}",
        "models",
        probe.models.len(),
        shown.join(", ")
    );
    if let Some(m) = model {
        if probe.models.iter().any(|x| x == m) {
            println!("  {:<11} '{m}' is offered", "model");
        } else {
            println!("  {:<11} '{m}' is NOT offered", "model");
            anyhow::bail!("provider '{name}' doesn't offer model '{m}'");
        }
    }
    Ok(())
}

/// Where a provider's credential comes from, without the credential.
fn auth_source(p: &Provider) -> String {
    match &p.spec.auth {
        None => "no auth".to_string(),
        Some(a) => match (&a.command, &a.env) {
            (Some(cmd), _) => format!("command: {}", cmd.first().map_or("", String::as_str)),
            (_, Some(var)) => format!("env: {var}"),
            _ => "auth: ?".to_string(),
        },
    }
}

/// `soda model ls|add|rm`.
pub fn model(action: ModelAction) -> anyhow::Result<()> {
    match action {
        ModelAction::Ls { vm } => {
            let vm = resolve_vm(vm)?;
            let policy = VmPolicy::load(&vm)?;
            if policy.models.is_empty() {
                // A declared VM's aliases come from the host config
                // (ADR-0022) — and `soda model add` is refused for one,
                // so the user-VM hint would point at a dead end.
                if crate::is_declared(&vm)? {
                    println!("'{vm}' has no model aliases");
                } else {
                    println!("'{vm}' has no model aliases (add one with `soda model add`)");
                }
                return Ok(());
            }
            for m in &policy.models {
                let api = match Provider::load_for_vm(&vm, &m.provider) {
                    Ok(p) => p.spec.api.to_string(),
                    Err(_) => "missing provider".to_string(),
                };
                let mode = if policy.is_metered(&m.alias) {
                    "limited"
                } else {
                    "unlimited"
                };
                println!(
                    "{:<24} -> {}/{}  ({api}, {mode})",
                    m.alias, m.provider, m.model
                );
            }
            Ok(())
        }
        ModelAction::Add {
            alias,
            target,
            initial_quota,
            vm,
        } => {
            let vm = resolve_vm(vm)?;
            refuse_declared_gateway_edit(&vm)?;
            let (provider_name, upstream) = target.split_once('/').ok_or_else(|| {
                anyhow::anyhow!("target must be <provider>/<model>, e.g. local/llama3.2")
            })?;
            let initial = initial_quota
                .as_deref()
                .map(quota::parse_tokens)
                .transpose()
                .map_err(|e| anyhow::anyhow!(e))?;
            if let Err(e) = Provider::load_for_vm(&vm, provider_name) {
                println!("warning: {e}");
            }
            apply_edit(&vm, |file| {
                let change = file
                    .set_model(&alias, provider_name, upstream, initial)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok(match change {
                    ModelChange::Added => Some(format!("added {alias} -> {target}")),
                    ModelChange::Repointed => Some(format!(
                        "re-pointed {alias} -> {target} (its balance is kept)"
                    )),
                    ModelChange::Unchanged => None,
                })
            })
        }
        ModelAction::Rm { alias, vm } => {
            let vm = resolve_vm(vm)?;
            refuse_declared_gateway_edit(&vm)?;
            apply_edit(&vm, |file| {
                if !file.remove_model(&alias).map_err(|e| anyhow::anyhow!(e))? {
                    anyhow::bail!("'{vm}' has no model alias '{alias}'");
                }
                Ok(Some(format!(
                    "removed {alias} (its quota history stays in the ledger)"
                )))
            })
        }
    }
}

/// `soda quota show|grant|unlimited|limited`.
pub fn quota(action: QuotaAction) -> anyhow::Result<()> {
    match action {
        QuotaAction::Show { vm } => show(&resolve_vm(vm)?),
        QuotaAction::Grant { alias, tokens, vm } => {
            let vm = resolve_vm(vm)?;
            grant(&vm, &alias, &tokens)
        }
        QuotaAction::Unlimited { alias, vm } => {
            set_mode(&resolve_vm(vm)?, alias, QuotaMode::Unlimited)
        }
        QuotaAction::Limited { alias, vm } => set_mode(&resolve_vm(vm)?, alias, QuotaMode::Limited),
    }
}

fn set_mode(vm: &str, alias: Option<String>, mode: QuotaMode) -> anyhow::Result<()> {
    refuse_declared_gateway_edit(vm)?;
    let what = match &alias {
        Some(a) => format!("'{a}'"),
        None => format!("all aliases on '{vm}'"),
    };
    let word = match mode {
        QuotaMode::Unlimited => "unlimited",
        QuotaMode::Limited => "limited",
    };
    apply_edit(vm, |file| {
        let changed = file
            .set_quota_mode(alias.as_deref(), mode)
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(changed.then(|| format!("quota for {what}: {word}")))
    })
}

fn grant(vm: &str, alias: &str, tokens: &str) -> anyhow::Result<()> {
    if !minnixsoda_common::vm::VmMeta::path(vm).is_file() {
        anyhow::bail!("no such VM '{vm}' — run `soda create {vm}` first");
    }
    let n = quota::parse_tokens(tokens).map_err(|e| anyhow::anyhow!(e))?;
    let delta = i64::try_from(n).map_err(|_| anyhow::anyhow!("token count too large"))?;
    let policy = VmPolicy::load(vm)?;
    if policy.model(alias).is_none() {
        println!("warning: '{vm}' has no model alias '{alias}' yet; the grant waits for it");
    }
    let ledger = Ledger::for_vm(vm);
    ledger.append(&Entry {
        ts: now_ts(),
        alias: alias.to_string(),
        delta,
        reason: Reason::Grant,
        tokens: None,
        estimated: false,
    })?;
    let balance = ledger.load()?.get(alias).map_or(0, |b| b.balance);
    println!("granted {n} tokens to '{alias}' on '{vm}' (balance {balance})");

    rt()?.block_on(async {
        let mut client = match ControlClient::connect(vm).await {
            Ok(c) => c,
            Err(e) if is_not_running(&e) => return Ok(()),
            Err(e) => anyhow::bail!("connecting to '{vm}' control socket: {e}"),
        };
        match client.request(&Request::QuotaReload).await? {
            Response::Ok => {
                println!("applied live to running VM '{vm}'");
                Ok(())
            }
            Response::Error { msg } => {
                println!("note: the running VM did not reload its quota: {msg}");
                Ok(())
            }
            other => anyhow::bail!("unexpected response from '{vm}': {other:?}"),
        }
    })
}

fn show(vm: &str) -> anyhow::Result<()> {
    let policy = VmPolicy::load(vm)?;
    // The running gateway's view is the live one; otherwise read the ledger.
    let live = rt()?.block_on(async {
        let mut c = ControlClient::connect(vm).await.ok()?;
        match c.request(&Request::QuotaGet).await.ok()? {
            Response::Quota { balances } => Some(balances),
            _ => None,
        }
    });
    let balances = match live {
        Some(b) => b,
        None => Ledger::for_vm(vm).load()?,
    };
    print_balances(&policy, &balances);
    Ok(())
}

fn print_balances(policy: &VmPolicy, balances: &Balances) {
    let gateway = policy.gateway.as_ref().is_some_and(|g| g.enabled);
    let access = policy.allows_service(minnixsoda_common::policy::INFERENCE_SERVICE);
    println!(
        "gateway: {}, guest access: {}",
        if gateway { "enabled" } else { "disabled" },
        if access { "granted" } else { "not granted" }
    );
    println!(
        "{:<24} {:>12} {:>12} {:>12} {:>12}",
        "ALIAS", "BALANCE", "GRANTED", "USED", "UNMETERED"
    );
    let mut aliases: Vec<&str> = policy.models.iter().map(|m| m.alias.as_str()).collect();
    // Removed aliases still have a history; show it too.
    for a in balances.keys() {
        if !aliases.contains(&a.as_str()) {
            aliases.push(a);
        }
    }
    for alias in aliases {
        let b = balances.get(alias).cloned().unwrap_or_default();
        let model = policy.model(alias);
        let balance = if model.is_some() && !policy.is_metered(alias) {
            "unlimited".to_string()
        } else {
            let initial = model.and_then(|m| m.initial_quota).unwrap_or(0);
            quota::shown_balance(&b, initial).to_string()
        };
        let note = if model.is_none() { "  (removed)" } else { "" };
        println!(
            "{alias:<24} {balance:>12} {:>12} {:>12} {:>12}{note}",
            b.granted, b.used, b.unmetered
        );
    }
}
