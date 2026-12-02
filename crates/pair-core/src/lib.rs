//! The editor-agnostic core of pair.
//!
//! [`engine`] is a reducer: it turns inputs (editor messages, agent tool
//! calls, clock ticks) into effects (editor messages, replies). [`runtime`]
//! runs it against real stdio and sockets. Everything else is plain data
//! and functions the reducer uses.

pub mod actions;
pub mod allow;
pub mod client;
pub mod discovery;
pub mod engine;
pub mod env;
pub mod runtime;
pub mod text;
pub mod watch;

#[cfg(test)]
mod engine_tests;
