//! Per-VM control socket protocol (ADR-0007): line-delimited JSON `Request` /
//! `Response` over `$XDG_RUNTIME_DIR/minnixsoda/<vm>/control.sock`. The
//! server side lives in the supervisor's control module.

use crate::policy::{PolicyMode, VmPolicy};
use crate::quota::Balances;
use crate::request::PendingRequest;
use serde::{Deserialize, Serialize};

/// What a running VM reports for `status`: its human state, the live policy
/// version, and how its policy composes ([`PolicyMode`]) — the supervisor's
/// **start-time snapshot** of the overlay stance (ADR-0022): the only way
/// to change it is a stop/start, so a host-config flip never changes what
/// a running VM composes or accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStatus {
    pub state: String,
    pub policy_version: u32,
    pub policy_mode: PolicyMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    PolicyGet,
    PolicySet {
        policy: VmPolicy,
    },
    Allow {
        rule: String,
    },
    Deny {
        rule: String,
    },
    Stop,
    /// Begin streaming the live event feed (ADR-0009).
    Subscribe,
    /// The live token balances (ADR-0020).
    QuotaGet,
    /// Re-read the quota ledger after the CLI appended a grant.
    QuotaReload,
    /// Approve or deny a parked egress request (ADR-0021). Idempotent: an
    /// unknown or expired id is `Ok` (the request died in between).
    RequestResolve {
        id: u64,
        allow: bool,
    },
    /// The live parked-egress-request table (ADR-0021), for a starting TUI.
    RequestList,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "resp", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Status {
        state: String,
        policy_version: u32,
        /// How this VM's policy composes, and whether runtime policy edits
        /// may push to it (the start-time snapshot, ADR-0022).
        policy_mode: PolicyMode,
    },
    Policy {
        policy: VmPolicy,
    },
    Quota {
        balances: Balances,
    },
    /// The live parked requests ([`Request::RequestList`]).
    Requests {
        requests: Vec<PendingRequest>,
    },
    Error {
        msg: String,
    },
}
