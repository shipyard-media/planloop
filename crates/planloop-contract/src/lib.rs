//! Planloop's schema 1 contract, as code.
//!
//! The JSON Schemas live in `contract/schemas/` at the workspace root and are embedded here
//! (through the `schemas` symlink in this crate, so the published package carries them).
//! This crate validates trace events, whole traces (replay), plan and session front matter,
//! and `config.yaml`. planloopd uses it to check what it writes; Logbook and other projects can
//! run the same fixtures in their CI. See SPEC.md for which rules are from the contract page and
//! which are proposed.

mod frontmatter;
pub mod paths;
mod replay;
mod schemas;
mod secrets;
mod time;

pub use frontmatter::{
    parse_front_matter, parse_front_matter_lenient, parse_plan_steps, FrontMatterError, PlanStep,
    MAX_FRONT_MATTER_LINES,
};
pub use replay::{validate_trace_replay, Violation};
pub use schemas::{
    validate_config_yaml, validate_front_matter, validate_review_verdict, validate_trace_event,
    FrontMatterKind,
};
pub use secrets::{
    find_secret, pem_append_has_orphan_end, pem_complete_prefix_end, redact_secrets,
    scan_value_for_secrets,
};
pub use time::parse_rfc3339_nanos;

/// The schema version these files implement (`urn:planloop:schema:1:*`).
pub const CONTRACT_VERSION: &str = "1";
