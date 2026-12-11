//! skipperd: the Skipper daemon. HTTP/1.1 + JSON + SSE on `$SHIPYARD_HOME/.run/skipper.sock`.
//!
//! Milestone 2: conversations, runs, a plan file per conversation, a model call through a
//! `config.yaml` alias (loopback OpenAI-compatible endpoints only), Wake traces, a derived
//! SQLite index, and recovery of interrupted runs. No tools yet.

pub mod config;
pub mod engine;
pub mod index;
pub mod model;
pub mod paths;
pub mod plan;
pub mod server;
pub mod trace;
pub mod util;

pub use server::{serve, ServeOptions};
