//! switchboard wakes live AI agent sessions with incoming chat messages and
//! routes their replies back to the chat.

pub mod acp;
pub mod agent;
mod board;
pub mod chat;
pub mod codex;
pub mod config;
pub mod delivery;
pub mod error;
mod events;
pub mod install;
mod linq;
pub mod mcp;
pub mod plugin;
pub mod session;
pub mod tools;
pub mod update;
mod wake;
