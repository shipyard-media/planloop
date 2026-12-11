//! Shipyard contract v0.1, as code.
//!
//! The JSON Schemas live in `contract/schemas/` at the workspace root and are embedded here.
//! This crate validates trace events, whole traces (replay), plan and session front matter,
//! and `config.yaml`. skipperd uses it to check what it writes; Logbook and other projects can
//! run the same fixtures in their CI. See SPEC.md for which rules are from the contract page and
//! which are proposed.

mod frontmatter;
mod replay;
mod schemas;
mod secrets;
mod time;

pub use frontmatter::{parse_front_matter, parse_plan_steps, FrontMatterError, PlanStep};
pub use replay::{validate_trace_replay, Violation};
pub use schemas::{
    validate_config_yaml, validate_front_matter, validate_trace_event, FrontMatterKind,
};
pub use secrets::{find_secret, redact_secrets, scan_value_for_secrets};
pub use time::parse_rfc3339_nanos;

/// The contract version these schemas implement.
pub const CONTRACT_VERSION: &str = "0.1";
