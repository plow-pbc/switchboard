//! iMessage through Linq: a client for Linq's REST API, and the webhook
//! events its CLI forwards.

mod client;
mod listener;
mod markdown;
mod message;
mod service;

pub use service::LinqService;
