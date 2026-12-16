//! # mecha-graph-core
//!
//! Personal knowledge graph core: ingest → enrich → resolve+link → retrieve.
//!
//! Three rules (spec §2):
//! 1. mecha-graph-core knows nothing about any agent. No MCP, no harness concepts.
//! 2. MCP (in `mecha-graph-mcp`) is the portability layer.
//! 3. Raw stays raw: transcripts live in their original stores; the graph
//!    holds distilled, linked knowledge with pointers back.
//!
//! The deliverable is not a database, it's a context pack (§1): every
//! interface returns a token-bounded, provenance-carrying, freshness-stamped
//! slice — see [`router::ContextPack`].

pub mod contacts;
pub mod context;
pub mod corrections;
pub mod db;
pub mod decay;
pub mod embed;
pub mod embed_model;
pub mod enrich;
pub mod entity_audit;
pub mod episode;
pub mod error;
pub mod eval;
pub mod evidence;
pub mod extract;
pub mod fact;
pub mod flags;
pub mod graph;
pub mod gtd;
pub mod ids;
pub mod integrations;
pub mod ladder;
pub mod ledger;
pub mod linkers;
pub mod llm;
pub mod migrations;
pub mod orgid;
pub mod precheck;
pub mod probe;
pub mod redact;
pub mod rollup;
pub mod router;
pub mod search;
pub mod shadow;
pub mod similar;
pub mod sources;
pub mod stats;
pub mod summarize;
pub mod trust;
pub mod verify;

pub use error::{Error, Result};

/// Re-exports so consumers (mecha-graph, mecha-graph-mcp) use the same versions.
pub use rusqlite;
pub use toml;
