//! Protocol messages.

use serde::{Deserialize, Serialize};

use crate::types::{HostDetail, HostStaticInfo, HostSummary};

/// Wire protocol version. Bumped on any incompatible change.
pub const PROTOCOL_VERSION: u16 = 2;

/// Default agent TCP port.
pub const DEFAULT_PORT: u16 = 9420;

/// Error codes carried by [`ServerMsg::Error`].
pub mod error_code {
    /// Client and agent protocol versions differ.
    pub const PROTOCOL_MISMATCH: u16 = 1;
    /// A message arrived out of order (for example before `Hello`).
    pub const BAD_REQUEST: u16 = 2;
    /// The agent hit an internal error.
    pub const INTERNAL: u16 = 3;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        protocol_version: u16,
        client_name: String,
    },
    RequestHistory {
        max_samples: u32,
    },
    SetSubscription {
        mode: SubscriptionMode,
        interval_ms: u32,
    },
    KillProcess {
        pid: u32,
        start_time_unix: u64,
        force: bool,
    },
    Ping(u64),
    // Append only. Sent only to agents reporting `supports_inspection()`.
    InspectProcess {
        pid: u32,
        start_time_unix: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscriptionMode {
    Overview,
    Detail,
}

// `Detail` dwarfs the other variants, but messages are short-lived and
// boxing would only add an allocation per frame.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        protocol_version: u16,
        host_info: HostStaticInfo,
        allow_actions: bool,
    },
    History {
        samples: Vec<HostSummary>,
    },
    Summary(HostSummary),
    Detail(HostDetail),
    ActionResult {
        ok: bool,
        message: String,
    },
    Error {
        code: u16,
        message: String,
    },
    Pong(u64),
    ProcessInspection(Result<ProcessInspection, String>),
}

/// One on-demand observation. References alone do not establish a wait.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessInspection {
    pub related: Vec<RelatedProcess>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelatedProcess {
    pub pid: u32,
    pub start_time_unix: u64,
    pub name: String,
    pub evidence: String,
    pub reference_only: bool,
}

impl ServerMsg {
    /// Whether the agent should zstd-compress this message when it is large.
    pub fn compressible(&self) -> bool {
        matches!(self, ServerMsg::History { .. } | ServerMsg::Detail(_))
    }
}

/// Allowed range for subscription intervals, in milliseconds.
pub const MIN_INTERVAL_MS: u32 = 250;
pub const MAX_INTERVAL_MS: u32 = 5000;

pub fn clamp_interval_ms(ms: u32) -> u32 {
    ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS)
}
