//! iMessage through Linq: a client for Linq's REST API, and reading the
//! webhook events its CLI forwards.

mod client;
mod message;

pub use client::{Chat, Client, Error};
pub use message::{Message, Received, RemoteFile, parse_received};
