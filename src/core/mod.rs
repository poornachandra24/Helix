//! # Core Runtime Subsystem
//!
//! This module contains the core orchestrator, memory/telemetry collectors, and session managers.
//!
//! ## Key Components
//!
//! - [`Engine`]: The central autonomous execution loop driving model query-response-action turns.
//! - [`ContextManager`]: Handles active memory/message token budgets and compactions.
//! - [`MetricsCollector`]: Records step execution latencies, tool call successes, and token costs.
//! - [`Session`]: Tracks historical chats, file targets, and database storage state.
//! - [`prompt`]: Builds the system prompt, including project instruction files.
//! - [`checkpoint`]: Workspace snapshots behind `/undo`.
//! - [`verify`]: Compiles edits and runs the project's tests.
//! - [`TelemetryManager`]: OpenTelemetry tracing manager backed by Pydantic Logfire with fine-tuning signal capture.

pub mod checkpoint;
pub mod context;
pub mod engine;
pub mod metrics;
pub mod persistence;
pub mod prompt;
pub mod telemetry;
pub mod verify;

pub use context::{ContextBudget, ContextManager, TokenEstimator};
pub use engine::Engine;
pub use metrics::{MetricsCollector, TurnMetrics, TurnTimer};
pub use persistence::{Session, SessionMeta, last_session_in, list_sessions};
pub use telemetry::TelemetryManager;
