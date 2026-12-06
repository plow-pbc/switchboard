//! iMessage through Linq: a client for Linq's REST API, and the webhook
//! events its CLI forwards or Linq posts to a webhook URL.

mod client;
mod listener;
mod markdown;
mod message;
mod service;
mod settings;
mod tunnel;
mod webhook;

pub use service::LinqProvider;
