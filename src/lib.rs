//! querywise library crate. The binary in `main.rs` is a thin wrapper around
//! these modules, which also lets integration tests reach them.

pub mod ai;
pub mod app;
pub mod audit;
pub mod config;
pub mod db;
pub mod gate;
pub mod mask;
pub mod mcp;
pub mod output;
pub mod policy;
pub mod query_input;
pub mod ui;
