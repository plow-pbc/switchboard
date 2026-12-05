//! iMessage through Linq: a client for Linq's REST API, and the webhook
//! events its CLI forwards.

mod client;
mod listener;
mod message;
mod service;

pub use client::{Chat, Client, Error};
pub use listener::Listener;
pub use message::{Message, Received, RemoteFile, parse_received};
pub use service::LinqService;
