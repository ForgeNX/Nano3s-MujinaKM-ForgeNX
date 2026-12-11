//! HTTP API server.
//!
//! Implements the REST API for external control and monitoring of the
//! miner. Built on Axum, binds to localhost only by default and does not
//! require authentication for local access.

pub mod commands;
mod auth;
mod dashboard;
mod registry;
mod server;
mod system;
mod v0;

pub use registry::BoardRegistration;
pub use server::{ApiConfig, serve};
pub(crate) use v0::cleanup_stale_staged_firmware;
