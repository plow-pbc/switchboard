//! switchboard wakes live AI agent sessions with incoming chat messages and
//! routes their replies back to the chat.

pub mod agent;
pub mod config;
pub mod delivery;
pub mod error;
pub mod install;
pub mod mcp;
pub mod provider;
pub mod session;
pub mod tools;
pub mod update;
mod wake;
