//! planloopd: the Planloop daemon. HTTP/1.1 + JSON + SSE on a 0600 Unix socket (see `paths`).
//!
//! Conversations, runs, a plan file per conversation, model calls through a `config.yaml`
//! alias (loopback OpenAI-compatible endpoints only), Wake traces, a derived SQLite index and
//! recovery of interrupted runs (M2); host MCP tools such as Musterbook with person-resolved
//! approvals (M4); and sandboxed work through exeat's socket API (M3).

pub mod access;
pub mod agy;
pub mod app_settings;
pub mod apple;
pub mod artifact;
pub mod assets;
pub mod attachments;
mod check;
pub mod coding;
pub mod compaction;
pub mod config;
pub mod conversations;
pub mod devices;
pub mod doctor;
pub mod engine;
pub mod evidence;
pub mod exeat;
pub mod family_models;
mod first_model;
pub mod github;
pub mod google;
pub mod index;
pub mod links;
pub mod long_run;
pub mod mac_command;
pub mod mac_risk;
pub mod macs;
pub mod mcp;
pub mod mcp_bridge;
pub mod model;
pub mod model_lines;
pub mod opening_line;
pub mod people;
pub mod photos;
pub mod spaces;
pub use planloop_contract::paths;
pub mod plan;
pub mod plan_limits;
pub mod plans;
pub mod preview;
mod profile;
pub mod prompt_cache;
pub mod remote;
pub mod request_limit;
pub mod routes;
pub mod run_steps;
pub mod schedule;
pub mod server;
pub mod settings;
pub mod shop;
pub mod skills;
pub mod steer;
pub mod steps;
pub mod subject;
pub mod symbols;
pub mod tailscale;
pub mod ticks;
pub mod tools;
pub mod trace;
pub mod transcript;
pub mod usage;
pub mod util;
mod verify_check;
pub mod voice;
pub mod web_search;
pub mod workflow;
pub mod workspace;

pub mod right_model;

pub use server::{serve, serve_with, Reach, RemoteListener, ServeOptions};
